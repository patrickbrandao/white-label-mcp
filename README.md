# white-label-mcp

Servidor MCP em container. Ele publica, via HTTP, o conteúdo de uma pasta: tools, skills, prompts e resources. Você escreve os arquivos; não escreve código de servidor.

Serve a quem já usa Docker e linha de comando e quer entregar comandos, scripts e textos a um agente, como o Claude Code ou o Codex.

## Da pasta vazia à primeira tool

Você precisa só do Docker, com o Docker Compose. Os comandos são para Linux, macOS ou WSL. Rode todos no mesmo terminal.

### 1. Crie a pasta e baixe o compose

```sh
mkdir -p meu-mcp/data/tools meu-mcp/data/bin
cd meu-mcp
curl -fsSLO https://github.com/patrickbrandao/white-label-mcp/releases/latest/download/docker-compose.yml
```

`data/` é a pasta publicada. O compose já traz os limites de memória, CPU e processos.

### 2. Escreva a tool

São dois arquivos: a declaração, que o agente lê, e o script, que o servidor executa.

```sh
cat > data/tools/dias_entre.yaml <<'FIM'
description: Conta os dias entre duas datas no formato AAAA-MM-DD
command: ["bash", "bin/dias_entre.sh", "{{inicio}}", "{{fim}}"]
params:
  inicio:
    type: string
    description: Data inicial, como 2026-01-31
    required: true
    pattern: "^[0-9]{4}-[0-9]{2}-[0-9]{2}$"
  fim:
    type: string
    description: Data final, como 2026-12-31
    required: true
    pattern: "^[0-9]{4}-[0-9]{2}-[0-9]{2}$"
FIM

cat > data/bin/dias_entre.sh <<'FIM'
set -euo pipefail
inicio=$(date -u -d "$1 00:00" +%s)
fim=$(date -u -d "$2 00:00" +%s)
echo "$(( (fim - inicio) / 86400 )) dias"
FIM
```

### 3. Crie um token e suba o servidor

Quem alcança o servidor pode executar as tools. O token impede isso.

```sh
echo "WLM_TOKEN=$(head -c 32 /dev/urandom | base64 | tr -dc 'A-Za-z0-9')" > .env
chmod 600 .env
docker compose up -d --wait
```

O `.env` guarda o token: não o ponha no Git.

O servidor responde em `http://localhost:8080/mcp`, só nesta máquina. Se a porta 8080 estiver ocupada, acrescente `WLM_PORT=8081` ao `.env`, repita o `up` e troque a porta nos comandos seguintes.

### 4. Confira com curl

```sh
. ./.env
curl -sS http://localhost:8080/mcp \
  -H "Authorization: Bearer $WLM_TOKEN" \
  -H 'Content-Type: application/json' \
  -H 'Accept: application/json, text/event-stream' \
  -H 'MCP-Protocol-Version: 2026-07-28' \
  -H 'Mcp-Method: tools/call' \
  -H 'Mcp-Name: dias_entre' \
  -d '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
        "name":"dias_entre",
        "arguments":{"inicio":"2026-01-01","fim":"2026-12-31"},
        "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                 "io.modelcontextprotocol/clientCapabilities":{}}}}'
```

A resposta termina assim:

```json
"isError":false,"content":[{"type":"text","text":"364 dias\n"}]}}
```

Se não funcionar, veja `docker compose logs` e a [solução de problemas](docs/operacao.md#solução-de-problemas).

### 5. Conecte um cliente

**Claude Code**

```sh
claude mcp add --transport http meu-mcp http://localhost:8080/mcp \
  --header "Authorization: Bearer $WLM_TOKEN"
claude mcp list
```

A lista mostra `meu-mcp` como `Connected`. Abra o `claude` nesta mesma pasta e peça: "Use o meu-mcp: quantos dias há entre 2026-01-01 e 2026-12-31?". Para valer em todas as pastas, acrescente `--scope user` ao `mcp add`. O token fica gravado na configuração do Claude Code.

**Codex**

```sh
export WLM_TOKEN
codex mcp add meu-mcp --url http://localhost:8080/mcp --bearer-token-env-var WLM_TOKEN
codex mcp list
```

O Codex guarda o nome da variável, não o token. Ela precisa existir no terminal em que você o abre. Ao [trocar o token](docs/acesso.md#trocar-o-token-global), lembre que ela também vale para o `docker compose`, acima do `.env`.

**Outros clientes**

Informe a URL `http://localhost:8080/mcp`, o transporte Streamable HTTP e o cabeçalho `Authorization: Bearer <token>`. Clientes que só conhecem o transporte antigo, HTTP+SSE, usam `http://localhost:8080/sse`.

### 6. Crie a sua

Copie os dois arquivos com outro nome e adapte. O nome do `.yaml` é o nome da tool, e o caminho do script em `command` é relativo a `data/`. Para testar com o curl do passo 4, troque `Mcp-Name`, `name` e `arguments`.

A mudança vale em até 30 segundos, sem reiniciar. Até lá, uma tool nova responde `Unknown tool`.

Para parar o servidor, rode `docker compose down`; para retirá-lo do Claude Code, `claude mcp remove meu-mcp`. O próximo passo é o guia de [tools](docs/tools.md).

## Guias

- [Conteúdo da pasta](docs/conteudo.md): arquivos, um ou vários servidores por container.
- [Tools](docs/tools.md): campos, exemplos em Bash, Python e Node, limites e erros.
- [Prompts, resources e skills](docs/prompts-resources-skills.md)
- [Acesso](docs/acesso.md): token, `Origin`, IP do cliente e proxy reverso.
- [Implantação](docs/implantacao.md): compose, `docker run`, variáveis, limites, atualização e imagem própria.
- [Operação](docs/operacao.md): logs, métricas e solução de problemas.

## Imagens

| Tag | Conteúdo |
|---|---|
| `latest` | Alpine, sh, bash, curl e jq |
| `full` | O mesmo, mais Python e Node |

Ficam em `ghcr.io/patrickbrandao/white-label-mcp`, com espelho em `docker.io/tmsoftbrasil/white-label-mcp`, para amd64 e arm64. Para usar a completa, ponha `WLM_IMAGE=ghcr.io/patrickbrandao/white-label-mcp:full` no `.env`.

## Versões do MCP

| Versão | Transporte |
|---|---|
| 2026-07-28 | Streamable HTTP, sem sessão |
| 2025-11-25, 2025-06-18 e 2025-03-26 | Streamable HTTP, com sessão |
| 2024-11-05 | HTTP+SSE, em `/sse` |

O cliente e o servidor negociam a versão; não há o que configurar.

## Desempenho

Medido com 1 núcleo, 32 MB de memória e 200 clientes simultâneos, com conteúdo em cache e sem contar os processos das tools.

| Cliente | p95 a 330 req/s | Vazão máxima | Memória em uso | Pico do container |
|---|---|---|---|---|
| 2026-07-28 | 0,52 ms | 6,0 mil req/s | 14,8 MB | 20,7 MB |
| 2025-11-25, com sessão | 0,51 ms | 6,1 mil req/s | 14,9 MB | 23,5 MB |
| 2024-11-05, HTTP+SSE | 0,58 ms | 6,4 mil req/s | 14,8 MB | 24,4 MB |

Medição de 2026-12-28 no CI deste repositório, em uma máquina virtual amd64 do GitHub, sem erros. A vazão máxima depende muito da máquina: ali, versões quase iguais deste código foram de 4 a 10 mil req/s. O pico inclui o cache de arquivos do sistema, que é liberado quando falta memória. Com a máquina ocupada por outros programas, a latência sobe. Para repetir: `./scripts/verify.sh full --only load`.

## Fora de escopo

- Painel web, usuários, papéis e login OAuth.
- TLS no próprio servidor: use um [proxy reverso](docs/acesso.md#proxy-reverso).
- Proxy de outros servidores MCP e conteúdo baixado de Git ou S3.
- Transporte stdio.
- Sampling, elicitation, roots e logging do protocolo.

## Projeto

[Especificações](specs/INDEX.md), [plano](specs/PLAN.md), [decisões](specs/decisions/HISTORY.md), [histórico de mudanças](CHANGELOG.md) e [regras para agentes](AGENTS.md).

## Licença

[Apache 2.0](LICENSE)
