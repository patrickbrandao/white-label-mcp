# Implantação

O [docker-compose.yml](../docker-compose.yml) do projeto é a forma recomendada: já traz a raiz somente leitura, os limites e a rotação dos logs. Ele lê os valores do arquivo `.env`, e o [.env.example](../.env.example) lista todos.

Antes de abrir o servidor a outras máquinas, leia [Acesso](acesso.md).

## Compose

| Comando | Efeito |
|---|---|
| `docker compose up -d --wait` | Cria ou atualiza o container |
| `docker compose logs -f` | Acompanha os logs, até `Ctrl+C` |
| `docker compose down` | Para e remove o container |

Depois de mudar o `.env`, repita o `up`. Mudanças na pasta publicada não exigem isso.

Para acrescentar algo sem mexer no arquivo baixado, como variáveis das tools, crie um `docker-compose.override.yml`. O Docker Compose junta os dois. Os guias trazem vários exemplos desse arquivo: se você já tiver um, junte as chaves nele, sem repetir `services` nem `white-label-mcp`.

A porta é publicada só em `127.0.0.1`. Para atender outras máquinas, use um [proxy reverso](acesso.md#proxy-reverso).

## Docker sem compose

Quem usa `docker run` precisa repetir os limites, inclusive `--tmpfs` e `--sysctl`:

```sh
docker run -d --name meu-mcp \
  --restart unless-stopped --stop-timeout 15 \
  --publish 127.0.0.1:8080:8080 \
  --volume "$PWD/data:/data:ro" \
  --env-file .env \
  --read-only \
  --tmpfs /tmp:size=64m,nr_inodes=16384,mode=1777 \
  --tmpfs /run:size=16m,nr_inodes=4096,mode=1777 \
  --tmpfs /dev/shm:size=16m,nr_inodes=4096,mode=1777 \
  --sysctl kernel.shmall=4096 \
  --sysctl kernel.msgmni=16 \
  --sysctl "kernel.sem=250 32000 32 128" \
  --cap-drop ALL --security-opt no-new-privileges:true \
  --cpus 1 --memory 256m --memory-swap 256m --pids-limit 512 --ulimit nofile=4096 \
  --log-driver json-file --log-opt max-size=10m --log-opt max-file=3 \
  ghcr.io/patrickbrandao/white-label-mcp:latest
```

Aqui o `.env` leva só variáveis do [servidor](#variáveis-do-servidor), sem aspas nos valores.

O **Podman sem root** pode recusar os três `--sysctl`. Nesse caso, retire-os, sabendo que uma tool passa a poder esgotar a memória com objetos System V. Publique ali só tools em que você confia.

## Limites do container

| Limite | Padrão | Variável do compose | Por que existe |
|---|---|---|---|
| Memória | 256 MB | `WLM_MEMORY` | Soma o servidor, as tools e as pastas temporárias. Não há swap além dela |
| CPU | 1 núcleo | `WLM_CPUS` | |
| Processos | 512 | `WLM_PIDS` | Contém uma tool que cria processos sem parar |
| Arquivos abertos | 4096 | `WLM_NOFILE` | Conexões e tools |
| `/tmp` | 64 MB, 16.384 arquivos | `WLM_TMP_SIZE` | O que se grava nela ocupa memória |
| `/run` | 16 MB, 4.096 arquivos | `WLM_RUN_SIZE` | Idem |
| `/dev/shm` | 16 MB, 4.096 arquivos | no arquivo | Idem; o `multiprocessing` do Python a usa |
| Memória, filas e semáforos System V | 16 MB, 16 filas, 128 conjuntos | `sysctls`, no arquivo | Sobrevivem à tool, e parte deles escapa do limite de memória |

O servidor sozinho cabe em **32 MB**. As tools precisam de mais: cada processo ocupa a própria memória. Só para iniciar, um Python leva cerca de 7 MB e um Node, 50 MB. Calcule `WLM_MEMORY` pela tool mais pesada vezes as chamadas simultâneas esperadas, e reduza `WLM_TOOL_MAX_TOTAL` se não houver memória para 100. Quando falta memória, o Linux encerra primeiro as tools, e o servidor continua.

O Docker inicia a verificação de saúde e cada `docker exec` dentro do container, e isso ocupa até 9 MB por alguns milissegundos. Os 32 MB já contam com uma verificação por vez: com esse limite, não use `docker exec`, porque esses processos não são encerrados antes do servidor.

Ao aumentar `WLM_TMP_SIZE` ou `WLM_RUN_SIZE`, aumente `WLM_MEMORY` também.

## Variáveis do container

Valem só com o compose:

| Variável | Padrão | Função |
|---|---|---|
| `WLM_IMAGE` | `ghcr.io/patrickbrandao/white-label-mcp:latest` | Imagem |
| `WLM_DATA_DIR` | `./data` | Pasta publicada, na sua máquina |
| `WLM_PORT` | `8080` | Porta na sua máquina |
| `WLM_CPUS` | `1` | Núcleos |
| `WLM_MEMORY` | `256m` | Memória |
| `WLM_TMP_SIZE` | `64m` | Tamanho de `/tmp` |
| `WLM_RUN_SIZE` | `16m` | Tamanho de `/run` |
| `WLM_PIDS` | `512` | Processos |
| `WLM_NOFILE` | `4096` | Arquivos abertos |

## Variáveis do servidor

| Variável | Padrão | Função |
|---|---|---|
| `WLM_ROOT` | `/data` | Pasta publicada, dentro do container |
| `WLM_LISTEN` | `0.0.0.0:8080` | Endereço HTTP dentro do container |
| `WLM_MODE` | `auto` | `auto`, `single` ou `multi`; veja [Conteúdo](conteudo.md#um-ou-vários-servidores) |
| `WLM_LOG_LEVEL` | `info` | `error`, `warn`, `info` ou `debug` |
| `WLM_TOKEN` | vazio | Token global |
| `WLM_TOKEN_FILE` | vazio | Arquivo com o token global |
| `TRUSTED_PROXIES` | vazio | Proxies confiáveis; vazio confia nas faixas privadas. Veja [Acesso](acesso.md#ip-do-cliente) |
| `WLM_ALLOWED_ORIGINS` | vazio | Páginas web aceitas; vazio aceita só as locais |
| `WLM_REFRESH_MODE` | `poll` | `poll`, `watch` ou `off`; veja [Conteúdo](conteudo.md#quando-uma-mudança-vale) |
| `WLM_REFRESH_INTERVAL` | `30s` | Intervalo entre as checagens da pasta |
| `WLM_IDLE_TIMEOUT` | `2m` | Tempo sem uso até liberar a memória do conteúdo |
| `WLM_CACHE_MAX_BYTES` | `16MiB` | Memória para o conteúdo, somados todos os servidores |
| `WLM_CACHE_MAX_FILE` | vazio | Maior arquivo guardado em memória. Vazio: 512 KiB ou `WLM_CACHE_MAX_BYTES`, o que for menor |
| `WLM_TOOL_TIMEOUT` | `30s` | Tempo máximo de uma tool |
| `WLM_TOOL_MAX_OUTPUT` | `128KiB` | Saída máxima de uma tool |
| `WLM_TOOL_MAX_PER_IP` | `30` | Tools simultâneas por IP de cliente |
| `WLM_TOOL_MAX_TOTAL` | `100` | Tools simultâneas no container |
| `WLM_SKILL_TOOLS` | `true` | Publica as skills também como tools |
| `WLM_SESSION_TIMEOUT` | `30m` | Validade, sem uso, da sessão de um cliente antigo |
| `WLM_SESSION_MAX` | `1000` | Sessões simultâneas de clientes antigos |
| `WLM_CONNECTION_MAX` | `1000` | Conexões simultâneas |
| `WLM_METRICS_LISTEN` | vazio | Endereço das [métricas](operacao.md#métricas); vazio desliga |

- O compose não repassa `WLM_ROOT`, `WLM_LISTEN` nem `WLM_TOKEN_FILE`. Quem precisar delas usa o `docker-compose.override.yml`.
- Durações levam unidade: `ms`, `s`, `m` ou `h`. Tamanhos levam `KiB` ou `MiB`. Os números são inteiros.
- Faixas aceitas:

  | Valor | De | Até |
  |---|---|---|
  | Durações | `100ms` | `168h` |
  | `WLM_CACHE_MAX_BYTES` e `WLM_CACHE_MAX_FILE`, que não pode ser maior que o primeiro | `1KiB` | `16384MiB` |
  | `WLM_TOOL_MAX_OUTPUT` | `1KiB` | `64MiB` |
  | `WLM_TOOL_MAX_PER_IP` e `WLM_TOOL_MAX_TOTAL` | 1 | 10.000 |
  | `WLM_SESSION_MAX` | 1 | 1.000.000 |
  | `WLM_CONNECTION_MAX` | 1 | 100.000 |

- `WLM_METRICS_LISTEN` não pode repetir `WLM_LISTEN`.
- Variável vazia equivale a ausente.
- Um valor inválido impede a partida, e o log cita a variável.
- As variáveis são lidas só na partida.
- Se `WLM_NOFILE` não comportar `WLM_CONNECTION_MAX`, o servidor reduz as conexões e registra `connection_max_reduced`.

## Atualização

As tags seguem a versão: `1.0.0` é fixa, `1.0` recebe correções e `latest` é a mais recente. A imagem com Python e Node acrescenta `-full`, como em `1.0.0-full`; `full` é a mais recente dela. Em produção, fixe a versão em `WLM_IMAGE` e leia o [histórico de mudanças](../CHANGELOG.md) antes de trocar.

Cada versão traz o próprio `docker-compose.yml`, com os limites dela. Atualize os dois juntos; seus ajustes ficam no `.env` e no `docker-compose.override.yml`. Com a versão fixa, troque antes a tag em `WLM_IMAGE`:

```sh
curl -fsSLO https://github.com/patrickbrandao/white-label-mcp/releases/latest/download/docker-compose.yml
docker compose pull
docker compose up -d --wait
```

Para voltar, ponha a tag anterior em `WLM_IMAGE`, baixe o arquivo daquela versão, trocando `latest/download` por `download/v0.1.1`, por exemplo, e repita os dois últimos comandos.

Sem compose, baixe a imagem, remova o container e repita o [`docker run`](#docker-sem-compose) com a tag desejada, para a frente ou para trás:

```sh
docker pull ghcr.io/patrickbrandao/white-label-mcp:latest
docker stop meu-mcp
docker rm meu-mcp
```

O servidor não guarda estado. Ao parar, ele espera até 10 s pelas chamadas em andamento; clientes com sessão se reconectam sozinhos ou pedem uma nova.

### Conferir a imagem

As imagens não têm assinatura nem SBOM. O que as identifica é o digest, igual nos dois registros:

```sh
docker buildx imagetools inspect ghcr.io/patrickbrandao/white-label-mcp:1.0.0
docker buildx imagetools inspect docker.io/tmsoftbrasil/white-label-mcp:1.0.0
```

Para receber sempre a mesma imagem, ponha o valor de `Digest` em `WLM_IMAGE`, como `ghcr.io/patrickbrandao/white-label-mcp@sha256:...`.

## Imagem própria

Se uma tool precisa de um programa que não está na imagem, estenda-a:

```dockerfile
# Dockerfile
FROM ghcr.io/patrickbrandao/white-label-mcp:latest
USER root
RUN apk add --no-cache bind-tools
USER 10001:10001
```

```yaml
# data/tools/dns.yaml
description: Consulta os endereços IPv4 de um domínio
command: ["dig", "+short", "{{dominio}}", "A"]
params:
  dominio:
    type: string
    description: Domínio, como exemplo.com
    required: true
    pattern: "^[A-Za-z0-9.-]+$"
```

```sh
docker build -t meu-mcp:1 .
echo "WLM_IMAGE=meu-mcp:1" >> .env
docker compose up -d --wait
```

- Volte sempre ao usuário `10001:10001`.
- Não troque o `ENTRYPOINT` nem o `HEALTHCHECK`. O servidor precisa ser o primeiro processo do container, para proteger os [tokens](acesso.md#proteja-o-ambiente-do-container).
- Para bibliotecas de Python, parta da imagem `full` e prefira os pacotes do Alpine, como `py3-requests`. `pip` e `npm` não vêm na imagem; `apk add py3-pip npm` os instala.
- Reconstrua com `docker build --pull` a cada versão nova da base.

## Docker Desktop

No macOS e no Windows, as permissões da pasta não são as reais: um arquivo que funciona ali pode ser ilegível no Linux para o UID 10001. A [atualização do conteúdo](conteudo.md#quando-uma-mudança-vale) também tem limites próprios.
