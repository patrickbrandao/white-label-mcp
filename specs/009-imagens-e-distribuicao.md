# 009 — Imagens e distribuição

Status: aprovada
Depende de: 001, 003

## Contexto
A imagem Docker é a forma de entrega do produto. A variante mínima serve à meta de baixo consumo; a completa evita que o usuário monte uma imagem só para ter Python ou Node.

## Variantes

| Variante | Conteúdo | Tags da versão 1.0.0 |
|---|---|---|
| Mínima | Alpine, binário, sh, bash, curl, jq | `1.0.0`, `1.0`, `latest` |
| Completa | Mínima, mais Python e Node | `1.0.0-full`, `1.0-full`, `full` |

## Requisitos
- RF-01: as duas variantes saem para `linux/amd64` e `linux/arm64`.
- RF-02: as imagens são publicadas em `ghcr.io/patrickbrandao/white-label-mcp` e `docker.io/tmsoftbrasil/white-label-mcp`, com o mesmo conteúdo.
- RF-03: a publicação ocorre só por tag de versão no Git, no formato `vX.Y.Z`. Versões de pré-lançamento não movem `latest` nem `full`. O fluxo tem duas etapas:
  1. a tag aciona o CI, que roda a verificação completa e publica no GHCR com o token do próprio GitHub Actions;
  2. `scripts/publish-hub.sh` copia cada tag do GHCR para o Docker Hub, a partir da máquina de desenvolvimento, e confere os digests. Assim o Docker Hub não exige segredo no GitHub.

  A tag precisa coincidir com a versão do `Cargo.toml`, apontar para um commit do `main` e ter a seção da versão no `CHANGELOG.md`. São publicados os mesmos arquivos de imagem que a verificação aprovou, sem recompilar. Os manifestos saem sempre no formato OCI; se o Docker gravou no formato dele, só os tipos de mídia do manifesto são convertidos, e config e camadas ficam iguais. Uma versão publicada nunca é sobrescrita; uma publicação interrompida pode ser retomada, desde que venha do mesmo commit. Só a resposta de que a própria tag não existe libera a escrita; qualquer outro erro do registro interrompe a publicação. As tags `X.Y`, `latest` e `full` acompanham a versão mais nova e não voltam para uma anterior. As imagens saem sem atestações de proveniência, que apareceriam como uma plataforma desconhecida. A cada push no `main`, o CI ensaia a publicação completa, com as imagens daquela execução e um registro descartável no próprio job, porque a diferença entre o Docker do CI e o da máquina de desenvolvimento só aparece ali. `scripts/check-release.sh` confere as duas variantes nos dois registros e nas duas plataformas.
- RF-04: o binário é estático, compilado em um estágio separado, com as dependências antes do código para aproveitar o cache de construção.
- RF-05: o processo roda com usuário sem privilégios, UID e GID 10001, e escuta na porta 8080.
- RF-06: a imagem funciona com a raiz somente leitura. A pasta de conteúdo é montada em `/data`, somente leitura, e `/tmp` e `/run` são `tmpfs`, disponíveis para as tools. No compose, os dois têm tamanho máximo, 64 MB e 16 MB, ajustáveis por `WLM_TMP_SIZE` e `WLM_RUN_SIZE`, e um teto de quantidade de arquivos, 16.384 e 4.096, e `/dev/shm` segue a mesma regra, com 16 MB e 4.096 arquivos, porque o que as tools gravam ali conta na memória do container; sem teto, arquivos esquecidos encerrariam o servidor por falta de memória. Memória, filas e semáforos System V também têm teto, por `sysctls` (`kernel.shmall`, `kernel.msgmni` e `kernel.sem`): sobrevivem à tool e parte deles nem conta no limite do container, de modo que uma tool poderia esgotar a memória da máquina. Quem usa `docker run` sem o compose precisa informar os mesmos limites.
- RF-07: a imagem define `HEALTHCHECK` com o próprio binário (`white-label-mcp healthcheck`).
- RF-08: um usuário pode estender a imagem com `FROM` e instalar os binários de que suas tools precisam.
- RF-09: versões de base do Alpine, Python e Node são fixadas no `Dockerfile`. Python é fixado na versão menor (3.14) e Node, na maior (26), que é a linha de suporte de cada um. A revisão exata não é fixada, porque sai do repositório do Alpine a cada correção. O estágio final roda `apk upgrade`, para levar as correções publicadas depois da imagem base. A imagem completa não traz `pip` nem `npm` utilizáveis; quem precisa deles estende a imagem.

## Compose
O [docker-compose.yml](../docker-compose.yml) da raiz é o exemplo de referência: raiz somente leitura, sem privilégios adicionais, sem `init` do Docker (ver [006](006-execucao-de-tools.md)), prazo de encerramento de 15 s, limites de CPU, memória, processos e arquivos abertos, com valores ajustáveis por `.env`. O [.env.example](../.env.example) lista as variáveis, sem segredos.

O limite de memória não admite swap extra (`memswap_limit` igual a `mem_limit`): sem isso, o Docker concede o mesmo tanto em swap, e uma tool com vazamento deixa a máquina inteira lenta antes de ser encerrada.

Cada release no GitHub traz o `docker-compose.yml` da versão como anexo, e o README baixa o da última release. Assim, o arquivo corresponde à imagem `latest`, e não ao que está em desenvolvimento no `main`.

O padrão de 256 MB de memória no compose reserva espaço para os processos das tools. A meta de 32 MB vale para o servidor e é medida à parte.

## Versionamento
SemVer. Antes da 1.0.0, uma quebra de compatibilidade muda o segundo número e é destacada no `CHANGELOG.md`. São contrato público: formato da pasta, variáveis de ambiente, URLs e tags das imagens. Exceção: os métodos e o formato da extensão de skills do MCP (007 RF-11 e RF-13) acompanham a extensão oficial, que ainda é Beta; se ela mudar de forma incompatível, o servidor muda junto em uma versão menor, com destaque no `CHANGELOG.md`. A pasta `skills/` e as tools automáticas de skills seguem o contrato normal.

## Critérios de aceite
- [x] As duas variantes iniciam nas duas plataformas com raiz somente leitura e sem privilégios. Evidência: `scripts/test-image.sh`, nos jobs nativos amd64 e arm64 do CI.
- [x] `docker compose config` valida o arquivo de exemplo. Evidência: `scripts/test-image.sh`.
- [x] Uma tool em Bash roda na mínima; uma em Python e outra em Node rodam na completa. Evidência: `scripts/test-image.sh`.
- [x] As imagens nos dois registros têm o mesmo digest por plataforma. Evidência: `scripts/publish-hub.sh` e `scripts/check-release.sh 1.0.0`, em 2026-12-28.

## Fora de escopo
Pacotes para sistemas operacionais, binários avulsos, Helm chart, assinatura de imagens e SBOM.

## Decisões relacionadas
- [0001](decisions/0001-decisoes-iniciais.md), [0013](decisions/0013-detalhes-provisorios.md), [0014](decisions/0014-execucao-automatica.md)
