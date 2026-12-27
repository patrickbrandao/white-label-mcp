# 002 — Organização do trabalho

Status: aprovada
Depende de: 000, 001

## Ferramenta
Claude Code. As regras comuns ficam em [AGENTS.md](../AGENTS.md) e cada papel tem um arquivo em `.claude/agents/`.

## Papéis e propriedade

| Papel | Responsabilidade | Pastas e arquivos |
|---|---|---|
| `protocolo` | Protocolo, transportes, sessões, acesso e limites por IP | `src/protocol/`, `src/transport/`, `src/access/` |
| `conteudo` | Leitura da pasta, cache e execução de tools | `src/content/`, `src/cache/`, `src/tools/` |
| `infra` | Configuração, observabilidade, imagem, CI e release | `src/main.rs`, `src/config/`, `src/observability/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `deny.toml`, `Dockerfile`, `.dockerignore`, `docker-compose.yml`, `.env.example`, `.github/`, `scripts/` |
| `revisor` | Revisão, testes de integração, carga e documentação de uso | `tests/`, `docs/` (exceto `docs/padroes-mcp.md`), `README.md` |
| `monitor-mcp` | Acompanhar os padrões MCP | `docs/padroes-mcp.md` e novos arquivos em `tasks/` |

- Cada papel escreve os testes de unidade dentro dos próprios módulos.
- Quem precisar de uma biblioteca nova pede ao papel `infra`, que altera `Cargo.toml`.
- `CHANGELOG.md` é de todos: cada entrega acrescenta a própria linha.
- `specs/` é alterada por quem conduz a sessão principal, antes do código. Um papel que perceba a necessidade registra uma tarefa.

## Git
- Trabalho direto no `main`, sem PR, com Conventional Commits.
- Cada agente trabalha em um worktree próprio. Ao terminar: atualiza com o `main`, roda a verificação rápida e integra. A integração é feita por um agente de cada vez.
- Conflito em arquivo de outro papel: quem integra não decide sozinho; devolve ao papel dono.

## Verificação
- **Rápida**, antes de cada commit: `./scripts/verify.sh quick`.
- **Completa**, no CI a cada push no `main` e antes de cada release: `./scripts/verify.sh full`.
- Se a completa falhar, corrigir vira prioridade e nenhuma tag de versão sai.
- Ao terminar, o agente diz qual nível rodou e o resultado.

O conteúdo de cada nível está em [010](010-qualidade-e-observabilidade.md).

## Fila de tarefas
`tasks/` fica fora do Git e, por isso, só existe no checkout principal. Agentes em worktree leem e atualizam a fila pelo caminho do checkout principal.

1. Pegar uma tarefa `aberta` cujas dependências já foram concluídas. Dependência concluída é a que não tem mais arquivo em `tasks/`.
2. Marcar `em-andamento` e preencher `responsavel` antes de começar. Ninguém pega tarefa já `em-andamento`.
3. Alterar apenas os arquivos listados na tarefa.
4. Ao concluir, remover o arquivo da tarefa e fazer o commit citando o ID, como `feat(cache): ... (task 012)`.
5. Problema encontrado no caminho vira tarefa nova.

## Definition of Done
- [ ] Código implementado conforme a spec.
- [ ] Testes que cobrem a mudança escritos e passando.
- [ ] Formatação e lint limpos; verificação rápida aprovada.
- [ ] Spec atualizada, se o comportamento mudou.
- [ ] Documentação de uso atualizada, quando aplicável.
- [ ] Linha acrescentada ao `CHANGELOG.md`.
- [ ] Arquivo da tarefa removido.

## Quando parar e perguntar ao humano
Somente diante do irreversível:
- publicar release, imagem ou tag;
- excluir algo que não possa ser recuperado;
- quebrar compatibilidade: formato da pasta, nomes de variáveis, URLs ou versões do MCP atendidas.

Nos demais casos, o agente decide, segue a spec e registra em uma ADR o que for significativo.

## Monitor dos padrões MCP
Uma vez por semana, compara as fontes listadas em [docs/padroes-mcp.md](../docs/padroes-mcp.md) com a última leitura. Havendo mudança, abre uma tarefa que descreve o que mudou e o impacto. Não altera specs nem código.

## Decisões relacionadas
- [0012](decisions/0012-trabalho-direto-no-main.md)
