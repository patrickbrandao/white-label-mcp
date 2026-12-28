# white-label-mcp

Servidor MCP em container que publica, via HTTP, o conteúdo de uma pasta montada: tools, skills, prompts e resources. O usuário não escreve código de servidor. A prioridade é atender mais clientes com menos CPU e RAM.

## Fonte da verdade
As especificações em `specs/` são a fonte da verdade. Toda mudança de comportamento começa pela spec. Spec em `rascunho` não autoriza implementação. Carregue cada uma sob demanda, a partir do índice.

@specs/INDEX.md
@specs/PLAN.md
@specs/002-organizacao-do-trabalho.md

## Antes de propor mudanças
Consulte `specs/decisions/`, começando por `HISTORY.md`. Não reabra uma decisão aceita sem um fato novo. Para mudá-la, proponha outra ADR.

## Fluxo de trabalho
- A sessão principal coordena: escolhe tarefas em `tasks/`, delega aos papéis, integra no `main` e faz push.
- Só ela altera `specs/`, `tasks/` e `CHANGELOG.md`.
- Altere apenas os arquivos da tarefa e as pastas do seu papel.
- Rode a verificação rápida antes do commit. Diga qual nível rodou e o resultado; não declare testes que não executou.
- Ao concluir, atenda a Definition of Done, cite o ID da tarefa no commit e devolva o hash.

## Regras do projeto
- JSON vence YAML sempre que existirem os dois.
- Nunca registre em log tokens, parâmetros ou saídas de tools.
- Nunca execute tools por shell.
- Não exponha segredos no Git.

## Comandos
- Preparar o shell: `. scripts/env.sh` (Rust e credenciais do Docker no PATH)
- Copiar uma versão do GHCR para o Docker Hub: `./scripts/publish-hub.sh <tag>`
- Conferir a versão, listar as tags ou extrair as notas: `./scripts/release.sh`
- Ensaiar a publicação em um registro local: `./scripts/rehearse-release.sh <pasta>`
- Testar uma versão publicada nos dois registros: `./scripts/check-release.sh <versão>`

A partir da fase 1 do plano:
- Compilar: `cargo build`
- Verificação rápida: `./scripts/verify.sh quick`
- Verificação completa: `./scripts/verify.sh full`
- Teste de resistência, cerca de 70 minutos, sozinho na máquina: `./tests/load/run.sh --endurance`
- Entradas aleatórias, 10 minutos por alvo: `./scripts/fuzz.sh 600`

## Estrutura
- `specs/`: especificações; `specs/decisions/`: decisões
- `tasks/`: fila de trabalho, fora do Git
- `tmp/`: arquivos temporários, fora do Git
- `docs/`: documentação de uso, derivada das specs
