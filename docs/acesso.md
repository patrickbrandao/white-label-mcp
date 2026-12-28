# Acesso

Quem alcança o servidor pode executar as tools. Antes de abri-lo a outras máquinas, defina um token, use HTTPS por um proxy reverso e confira o IP do cliente.

## Token

O cliente envia `Authorization: Bearer <token>`. Há dois tokens possíveis:

- **global**, em `WLM_TOKEN`, vale para todos os servidores do container;
- **do servidor**, em `server.yaml`, vale só para ele.

| Global | Do servidor | Quem entra |
|---|---|---|
| não | não | qualquer um, com o aviso `access_open` no log |
| sim | não | quem traz o global |
| não | sim | quem traz o do servidor |
| sim | sim | quem traz um dos dois |

**Defina sempre `WLM_TOKEN`.** Com ele, nenhum servidor fica aberto, mesmo que o `server.yaml` falte ou esteja incompleto. Sem ele, basta esquecer ou apagar esse arquivo para o acesso ficar livre. Veja como [criar um servidor com token próprio](conteudo.md#criar-um-servidor-com-token-próprio).

O [roteiro do README](../README.md#3-crie-um-token-e-suba-o-servidor) gera um e o põe no `.env`, que não deve ir para o Git.

O token tem até 4096 caracteres ASCII, sem espaços. Token errado ou ausente responde 401. Token na URL não é aceito. Não há limite de tentativas; por isso ele precisa ser longo e aleatório.

No modo vários, quem não tem token ainda descobre se uma pasta existe: a resposta é 401 se existe e 404 se não. Não ponha no nome da pasta algo reservado, como o nome de um cliente.

### Trocar o token global

```sh
unset WLM_TOKEN
install -m 600 /dev/null .env.novo
grep -v '^WLM_TOKEN=' .env >> .env.novo
echo "WLM_TOKEN=$(head -c 32 /dev/urandom | base64 | tr -dc 'A-Za-z0-9')" >> .env.novo
mv .env.novo .env
docker compose up -d --wait
```

O `unset` importa: uma variável exportada no terminal, como pede o Codex, vale mais do que o `.env`, e o container continuaria com o token antigo. O antigo vale até o `up`; depois, os clientes recebem 401 até receberem o novo. No Claude Code, rode `claude mcp remove meu-mcp` e repita o `mcp add` do README, depois de `. ./.env`.

### Token por servidor

```yaml
# data/suporte/server.yaml
token:
  env: TOKEN_SUPORTE
```

```yaml
# docker-compose.override.yml
services:
  white-label-mcp:
    environment:
      TOKEN_SUPORTE: ${TOKEN_SUPORTE:?defina no .env}
```

| Forma | Observação |
|---|---|
| `env` | A mais protegida: as tools não conseguem ler |
| `file` | Caminho absoluto no container. As tools conseguem ler o arquivo |
| `value` | O token fica na pasta publicada, ao alcance das tools. Gera aviso no log |

Se a variável ou o arquivo não existir ou estiver vazio, aquele servidor responde 503 a todos.

Com `file` e `value`, a troca vale sem reiniciar, quando o servidor [percebe a mudança](conteudo.md#quando-uma-mudança-vale). Só então o token antigo deixa de valer e os canais de eventos abertos com ele são encerrados:

| Situação | Quando |
|---|---|
| Servidor em uso | Em até `WLM_REFRESH_INTERVAL`, 30 s |
| Servidor ocioso | Na requisição seguinte, de qualquer cliente |
| `WLM_REFRESH_MODE=off` | Ao reiniciar, ou depois que a memória for liberada por falta de uso |

O mesmo vale para retirar o token. Para cortar o acesso na hora, rode `docker compose restart`. Com `env`, mude o valor e rode `docker compose up -d --wait`, que recria o container.

### Token em arquivo

O token global também pode vir de um segredo do Docker. `WLM_TOKEN` e `WLM_TOKEN_FILE` não podem ser usadas juntas. O arquivo é lido uma vez, na partida; grave-o antes de iniciar o container e reinicie para trocar o token:

```yaml
# docker-compose.override.yml
services:
  white-label-mcp:
    environment:
      WLM_TOKEN: ""
      WLM_TOKEN_FILE: /run/secrets/wlm_token
    secrets: [wlm_token]
secrets:
  wlm_token:
    file: ./wlm_token
```

O arquivo precisa ser legível pelo UID 10001, e por isso as tools também o leem. `WLM_TOKEN` é mais protegida.

### Proteja o ambiente do container

O servidor impede que as tools leiam os tokens do ambiente dele. Três cuidados mantêm essa proteção:

- **Não troque o healthcheck da imagem por um comando de shell.** O shell receberia os tokens no ambiente, e uma tool poderia lê-los.
- **Não use `init: true` nem `docker run --init`**, pelo mesmo motivo.
- **`docker exec` expõe os tokens às tools enquanto durar.** Se precisar dele, esvazie as variáveis com tokens: `docker compose exec -e WLM_TOKEN= white-label-mcp sh`.

## `Origin`

Navegadores enviam o cabeçalho `Origin`. Por padrão, só são aceitas páginas de `localhost`, `127.0.0.1` e `[::1]`; as demais recebem 403. Clientes que não são navegadores não enviam `Origin` e não são afetados.

Para liberar uma aplicação web, liste as origens. A lista substitui o padrão:

```sh
WLM_ALLOWED_ORIGINS=https://app.exemplo.com,http://localhost:3000
```

Cada uma tem esquema, host e, se preciso, porta, sem caminho. `*` não é aceito.

## IP do cliente

O IP serve aos limites por cliente e aos logs. Atrás de um proxy, ele vem de `X-Forwarded-For`, lido da direita para a esquerda, até 30 entradas e 2048 caracteres, ou de `X-Real-IP`. O servidor só acredita nesses cabeçalhos se a conexão vier de um proxy confiável.

Com `TRUSTED_PROXIES` vazia, são confiáveis as faixas privadas, como `10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16` e a própria máquina. Isso funciona sem configuração com um proxy na rede do Docker, mas um cliente que chegue direto de uma dessas faixas pode forjar o cabeçalho e escapar do limite.

Preencha `TRUSTED_PROXIES` nestes casos:

| Situação | Valor |
|---|---|
| Clientes em rede privada, VPN ou CGNAT, atrás de um proxy | O IP exato do proxy, como `172.30.0.250` |
| Porta exposta em rede privada, sem proxy | `127.0.0.1`, que só confia no próprio container |
| Docker que entrega as conexões com o IP do gateway, sem proxy | `127.0.0.1` |
| Proxy na mesma rede do container (`network_mode`) | `127.0.0.1,::1` |

- A lista aceita IPs e prefixos, separados por vírgula, e **substitui** o padrão.
- **Gateway:** o Docker Desktop, o modo rootless e algumas configurações do Linux mostram todas as conexões como vindas do gateway da rede, por exemplo `172.17.0.1`. Nesse caso, sem proxy, todos os clientes dividem um só limite.
- **`::1`:** um proxy local que se conecta a `localhost` pode chegar por IPv6. Só com `127.0.0.1` na lista, ele seria tratado como o cliente. Inclua os dois.

Confira nos logs. Cada evento `request` traz `client_ip`, a origem do valor em `client_ip_source` (`x-forwarded-for`, `x-real-ip` ou `tcp`) e `peer_ip`, o IP da conexão. O evento `configuration`, na partida, mostra a lista em vigor. O aviso `client_ip_header_missing` indica que uma conexão de faixa confiável chegou sem os cabeçalhos: é normal sem proxy; com proxy, falta configurá-lo.

IPv6 é agrupado por bloco /64.

## Proxy reverso

O servidor fala só HTTP/1.1, sem TLS. Fora da máquina local, ponha-o atrás de um proxy com HTTPS. O proxy precisa:

- enviar `X-Forwarded-For` ou `X-Real-IP`;
- não acumular a resposta, por causa dos canais SSE;
- esperar mais do que a tool mais demorada, somada à espera na fila;
- repassar o caminho sem mudá-lo;
- limitar as conexões por IP. O servidor só limita o total, em `WLM_CONNECTION_MAX`, e um cliente sozinho pode ocupá-lo.

Os dois exemplos usam um `docker-compose.override.yml`, que o Docker Compose soma ao `docker-compose.yml`. Ele retira a porta publicada, põe os dois containers em uma rede e fixa o IP do proxy, para informá-lo em `TRUSTED_PROXIES`. O número é alto porque o Docker distribui os primeiros da rede aos outros containers. Se a sub-rede já estiver em uso, troque-a nos três lugares. Os exemplos foram testados com o Docker Compose 5.8.1; se o seu não reconhecer `!reset`, atualize-o. O certificado fica em `certs/`. O limite de 100 por IP é um ponto de partida: aumente-o se muitos clientes saem pelo mesmo endereço. Acima dele, o Nginx responde 503, e o Traefik, 429.

### Nginx

```yaml
# docker-compose.override.yml
services:
  white-label-mcp:
    ports: !reset []
    environment:
      TRUSTED_PROXIES: 172.30.0.250
    networks: [proxy]
  nginx:
    image: nginx:1.30
    restart: unless-stopped
    ports: ["443:443"]
    volumes:
      - ./nginx.conf:/etc/nginx/conf.d/default.conf:ro
      - ./certs:/etc/nginx/certs:ro
    networks:
      proxy:
        ipv4_address: 172.30.0.250
networks:
  proxy:
    ipam:
      config:
        - subnet: 172.30.0.0/24
```

```nginx
# nginx.conf
limit_conn_zone $binary_remote_addr zone=por_ip:10m;

server {
  listen 443 ssl;
  server_name mcp.exemplo.com;
  ssl_certificate     /etc/nginx/certs/mcp.crt;
  ssl_certificate_key /etc/nginx/certs/mcp.key;
  limit_conn por_ip 100;

  location / {
    proxy_pass http://white-label-mcp:8080;
    proxy_http_version 1.1;
    proxy_set_header Connection "";
    proxy_set_header Host $host;
    proxy_set_header X-Real-IP $remote_addr;
    proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
    proxy_buffering off;
    proxy_read_timeout 5m;
  }
}
```

### Traefik

```yaml
# docker-compose.override.yml
services:
  white-label-mcp:
    ports: !reset []
    environment:
      TRUSTED_PROXIES: 172.30.0.250
    networks: [proxy]
  traefik:
    image: traefik:3.8
    restart: unless-stopped
    command:
      - --entrypoints.websecure.address=:443
      - --providers.file.filename=/etc/traefik/mcp.yml
    ports: ["443:443"]
    volumes:
      - ./traefik.yml:/etc/traefik/mcp.yml:ro
      - ./certs:/certs:ro
    networks:
      proxy:
        ipv4_address: 172.30.0.250
networks:
  proxy:
    ipam:
      config:
        - subnet: 172.30.0.0/24
```

```yaml
# traefik.yml
http:
  routers:
    mcp:
      rule: Host(`mcp.exemplo.com`)
      entryPoints: [websecure]
      service: mcp
      middlewares: [por-ip]
      tls: {}
  middlewares:
    por-ip:
      inFlightReq:
        amount: 100
        sourceCriterion:
          ipStrategy:
            depth: 0
  services:
    mcp:
      loadBalancer:
        servers:
          - url: http://white-label-mcp:8080
tls:
  certificates:
    - certFile: /certs/mcp.crt
      keyFile: /certs/mcp.key
```

O Traefik já envia `X-Forwarded-For` e não acumula respostas. Quem usa o provider do Docker escreve o mesmo roteador e o mesmo serviço em labels.

Para conferir, com o domínio apontando para o proxy:

```sh
curl https://mcp.exemplo.com/healthz
```

A resposta é `ok`. O endereço para os clientes passa a ser `https://mcp.exemplo.com/mcp`. As [métricas](operacao.md#métricas) ficam em outra porta, que o proxy não publica.

## Fora de escopo

OAuth, usuários, papéis, permissão por tool, TLS no próprio servidor e bloqueio por excesso de tentativas.
