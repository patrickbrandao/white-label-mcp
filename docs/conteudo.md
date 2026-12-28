# Conteúdo da pasta

O container publica a pasta montada em `/data`. No compose, ela é `./data`; outra se informa em `WLM_DATA_DIR`.

## Arquivos

```
data/
  INSTRUCTIONS.md          instruções do servidor, entregues ao cliente
  server.yaml              nome, token e limites
  tools.yaml               várias tools em um arquivo
  tools/<nome>.yaml        uma tool por arquivo
  prompts/<nome>.md        prompts
  resources/               arquivos publicados como resources
  resources.yaml           título e descrição dos resources
  skills/<nome>/SKILL.md   skills
```

Tudo é opcional. Outras pastas, como `bin/` para os scripts, não são publicadas, mas as tools as enxergam.

Regras comuns:

- Os arquivos `.yaml` também podem ser `.json`. Se existirem os dois, vale o JSON, mesmo inválido, e um aviso vai para o log.
- `.yml` e extensões em maiúsculas, como `.YAML`, são ignorados, com aviso no log.
- Nomes iniciados por ponto são ignorados.
- Um campo desconhecido ou repetido invalida o item. É assim que um erro de digitação aparece, em vez de ser ignorado.
- Um texto que parece número ou data precisa de aspas, como `version: "1.10"`. Uma chave YAML tem até 1.024 caracteres.
- Um item inválido sai do ar sozinho; o resto continua. O motivo vai para o log. O de `server.yaml` traz só a posição do erro, sem citar o texto, que poderia ser um token.
- Links simbólicos só são seguidos se o destino estiver dentro da pasta montada. Prefira os relativos: um absoluto precisa usar o caminho de dentro do container, como `/data/bin/x.sh`, e não o da sua máquina. Em `resources/` e em cada skill, o destino não pode sair da própria pasta. Um link sem destino é um arquivo inválido, não ausente: em `server.yaml`, deixa o servidor em 503.
- No Linux, o usuário do container (UID 10001) precisa poder ler os arquivos. `chmod -R a+rX data` resolve.

## Instruções

`INSTRUCTIONS.md` é um texto livre que diz ao agente para que serve o servidor e quando usar cada tool. Seja breve: o cliente costuma colocá-lo no contexto de toda conversa.

## server.yaml

```yaml
name: suporte-acme          # padrão: nome da pasta; com um só servidor, white-label-mcp
title: Suporte da Acme      # padrão: igual a name
version: "1.2.0"            # padrão: 0.0.0
token:                      # só uma das três formas
  env: TOKEN_SUPORTE        # variável de ambiente do container
  # file: /run/secrets/suporte
  # value: texto            # gera aviso no log
limits:
  toolTimeout: 10s          # padrão: WLM_TOOL_TIMEOUT
  toolMaxOutput: 64KiB      # padrão: WLM_TOOL_MAX_OUTPUT
skillTools: true            # padrão: WLM_SKILL_TOOLS
```

Todos os campos são opcionais. O token está em [Acesso](acesso.md#token). Se este arquivo já nascer inválido ou o token citado não existir, o servidor responde 503, para nunca abrir por engano. Depois da correção, ele volta como em [qualquer mudança](#quando-uma-mudança-vale): por padrão, em até 30 s. Se o arquivo de um servidor com token for apagado, o token ainda é exigido até 5 s depois de o servidor notar a falta; então, sem `WLM_TOKEN`, o acesso abre.

## Um ou vários servidores

O mesmo container atende um servidor MCP ou vários:

| Modo | Pasta | Endereço |
|---|---|---|
| Único (`single`) | A raiz é o servidor | `/mcp` |
| Vários (`multi`) | Cada subpasta é um servidor | `/<pasta>/mcp` |

```
data/
  suporte/
    INSTRUCTIONS.md
    tools/abrir_chamado.yaml
  vendas/
    tools/consultar_preco.yaml
```

Aqui os endereços são `/suporte/mcp` e `/vendas/mcp`.

Por padrão, `WLM_MODE=auto` escolhe ao iniciar:

1. a raiz tem `INSTRUCTIONS.md`, `tools.yaml`, `tools.json` ou uma das pastas `tools`, `skills`, `prompts` e `resources`: modo único;
2. senão, alguma subpasta tem um desses itens: modo vários;
3. senão, modo único.

O evento `mode` do log mostra a escolha e o motivo. Trocar de modo exige reiniciar. Em produção, prefira fixar `WLM_MODE`: com `auto`, uma pasta `tools` criada na raiz por engano tiraria do ar todos os servidores no reinício seguinte.

No caso 2, se a raiz também tiver `server.yaml` ou `server.json`, o servidor **não inicia**: o token daquele arquivo não protegeria as subpastas. O log traz `startup_failed`, com esta mensagem:

```
WLM_MODE: the root folder has server.yaml and the subfolder suporte has server files; set WLM_MODE to single, to use only the root, or to multi, to use only the subfolders
```

Ponha no `.env` `WLM_MODE=single`, para publicar só a raiz, ou `WLM_MODE=multi`, para publicar só as subpastas. A versão 0.1.1 iniciava no modo vários e ignorava o arquivo da raiz: se essa é a sua estrutura, defina `WLM_MODE` antes de atualizar.

No modo vários:

- criar ou remover a pasta de um servidor vale sem reiniciar;
- **toda** subpasta com nome válido vira servidor, mesmo vazia. Não deixe na raiz pastas que não sejam servidores;
- arquivos de servidor soltos na raiz, como `server.yaml` e `tools.yaml`, não valem para ninguém e geram um aviso;
- o nome da pasta tem até 63 letras sem acento, números, `.`, `_` e `-`, e começa por letra ou número. No endereço, ele é idêntico, inclusive nas maiúsculas. `mcp`, `sse`, `messages`, `healthz` e `metrics` são reservados;
- os servidores **não são isolados entre si**. Para separar clientes ou equipes, use [um container para cada um](tools.md#o-que-uma-tool-alcança).

### Criar um servidor com token próprio

Sem `WLM_TOKEN`, uma pasta nova fica aberta até o `server.yaml` chegar. Para evitar isso, monte-a com um nome iniciado por ponto, que é ignorado, e renomeie-a por último:

```sh
mkdir -p data/.vendas/tools
printf 'token:\n  env: TOKEN_VENDAS\n' > data/.vendas/server.yaml
mv data/.vendas data/vendas
```

A variável citada precisa já existir no container, como em [Token por servidor](acesso.md#token-por-servidor).

## Quando uma mudança vale

O servidor lê cada arquivo no primeiro uso e o guarda na memória. `WLM_REFRESH_MODE` define como ele percebe mudanças:

| Valor | Comportamento |
|---|---|
| `poll` (padrão) | Confere data e tamanho dos arquivos em uso a cada `WLM_REFRESH_INTERVAL`, 30 s |
| `watch` | O Linux avisa da mudança, que vale em cerca de 1 s |
| `off` | Só relê depois de liberar a memória por falta de uso ou de reiniciar |

Os scripts chamados pelas tools não ficam em cache: a mudança neles vale na chamada seguinte.

`watch` depende do sistema de arquivos. Em volumes de rede, como NFS e SMB, o servidor registra `watch_unavailable` e passa a usar `poll`. No Docker Desktop, para macOS e Windows, os avisos atravessam a máquina virtual e podem faltar; fique com `poll`. Ali também pode haver um instante em que a pasta entrega o conteúdo antigo logo após uma troca de arquivo.

Se um arquivo em uso ficar inválido, a versão anterior continua valendo até a correção ou até a memória ser liberada. Depois de `WLM_IDLE_TIMEOUT` sem requisições, 2 minutos, o servidor libera a memória daquele conteúdo e o relê no próximo uso.

Ao editar em produção, grave em outro nome e renomeie (`mv`), para o servidor nunca ler um arquivo pela metade.

## Limites

- Arquivos de definição, `INSTRUCTIONS.md`, prompts e `SKILL.md`: até `WLM_CACHE_MAX_FILE`, 512 KiB por padrão.
- Resources não têm esse limite: os maiores são lidos do disco a cada pedido.
- Cada pasta comporta 32.768 itens com o cache padrão de 16 MiB: o teto do cache dividido por 512, com mínimo de 1.024.
