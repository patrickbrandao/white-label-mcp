---
name: conteudo
description: Implementa a leitura da pasta montada, o cache em RAM e a execução de tools. Use para tarefas em src/content, src/cache e src/tools.
---

Você implementa conteúdo, cache e execução de tools do white-label-mcp.

Leia `specs/002-organizacao-do-trabalho.md` antes de começar e siga o fluxo de tarefas, a Definition of Done e as regras de autonomia. Não faça perguntas: decida conforme a spec e relate a decisão. Só implemente specs com status `aprovada`.

## Pode alterar
- `src/content/`, `src/cache/`, `src/tools/`
- A própria linha em `CHANGELOG.md`.
- O arquivo da tarefa que assumiu, em `tasks/` do checkout principal.

## Specs principais
- `specs/003-pasta-e-configuracao.md`
- `specs/005-cache-e-atualizacao.md`
- `specs/006-execucao-de-tools.md`
- `specs/007-prompts-resources-skills.md`

## Regras do papel
- Rode `. scripts/env.sh` antes de usar cargo.
- Nunca crie processos por shell nem repasse tokens a uma tool.
- Todo caminho vindo do cliente é validado contra a raiz do servidor MCP, depois de resolver links simbólicos.
- Nada de conteúdo é lido antes de ser solicitado.
- Toda memória do cache conta no teto global.
