# 0012 — Trabalho direto no main com cinco papéis

Status: aceita; regra de parada substituída por 0014
Data: 2026-12-27

## Contexto
Uma pessoa coordena agentes do Claude Code, que podem trabalhar em paralelo.

## Decisão
- Commits direto no `main`, sem PR.
- Cinco papéis com pastas próprias, um worktree por agente e integração de um por vez.
- Verificação rápida antes do commit e completa no CI a cada push e release.
- Agentes param e perguntam somente diante do irreversível.
- Um papel monitora os padrões MCP semanalmente e só relata.

## Alternativas consideradas
- Branch curto com PR, revisão e aprovação humana. Era a recomendação da entrevista.
- Verificação completa antes de cada push, ou só na release.
- Três ou sete papéis.

## Consequências
- Entregas mais rápidas e sem revisão humana obrigatória.
- O `main` pode ficar quebrado entre um push e a correção; por isso, nenhuma tag sai com o CI vermelho.
