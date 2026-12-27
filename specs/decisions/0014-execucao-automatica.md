# 0014 — Execução automática até a 1.0.0

Status: aceita
Data: 2026-12-27

## Contexto
A [0012](0012-trabalho-direto-no-main.md) mandava os agentes pararem diante do irreversível, como publicar uma release. O responsável pelo projeto decidiu que o desenvolvimento, das specs ao software pronto, deve ocorrer sem interação, inclusive as publicações.

## Decisão
- Nenhum agente para e pergunta até a versão 1.0.0. O que é autorizado e o que nunca é permitido está em [002](../002-organizacao-do-trabalho.md).
- A versão 1.0.0 passa a ser o alvo, em uma quinta fase com critérios verificáveis, no [plano](../PLAN.md).
- O CI publica no GHCR com o token do GitHub Actions. O Docker Hub recebe uma cópia feita da máquina de desenvolvimento, que já tem o acesso salvo.

Esta decisão substitui só a regra de parada da 0012; o restante dela continua valendo.

## Alternativas consideradas
- Manter a autorização humana para releases.
- Publicar no Docker Hub pelo CI, com um token cadastrado como segredo no GitHub. Exigiria uma credencial nova.

## Consequências
- Uma versão com defeito pode ser publicada sem revisão humana. A defesa são a verificação completa, a revisão por agentes independentes e o teste das imagens publicadas.
- Tags publicadas não são reescritas: uma correção sai em versão nova.
- A publicação no Docker Hub depende desta máquina ligada e com a sessão do Docker válida.

## Evidência
Em 2026-12-27, um ensaio publicou a tag `preflight` no GHCR pelo CI e a copiou para o Docker Hub, com digests iguais e leitura pública.
