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
| `infra` | Configuração, observabilidade, imagem, CI e release | `src/main.rs`, `src/lib.rs`, `src/config/`, `src/observability/`, `Cargo.toml`, `Cargo.lock`, `rust-toolchain.toml`, `rustfmt.toml`, `deny.toml`, `.gitignore`, `fuzz/`, `Dockerfile`, `.dockerignore`, `docker-compose.yml`, `.env.example`, `.github/`, `scripts/` |
| `revisor` | Revisão, testes de integração, carga e documentação de uso | `tests/`, `docs/` (exceto `docs/padroes-mcp.md`), `README.md` |
| `monitor-mcp` | Acompanhar os padrões MCP | `docs/padroes-mcp.md` |

- Na tarefa do esqueleto, `infra` cria todos os módulos de `src/`; depois, cada um é do seu dono.
- Cada papel escreve os testes de unidade dentro dos próprios módulos.
- Quem precisar de uma biblioteca nova pede ao papel `infra`, que altera `Cargo.toml`.
- `CHANGELOG.md`, `specs/` e `tasks/` são alterados só pela sessão principal, chamada aqui de coordenador.
- A spec muda antes do código. Um papel que perceba a necessidade a descreve ao entregar o trabalho.

## Git
- Trabalho direto no `main`, sem PR, com Conventional Commits.
- Cada agente trabalha em um worktree próprio, que nasce de `origin/main`. Ele faz commit no próprio branch, com a verificação rápida aprovada, e devolve o hash.
- O coordenador integra um branch de cada vez no `main`, roda a verificação rápida e faz push em seguida. Sem o push, as frentes seguintes não enxergam a mudança.
- O `monitor-mcp` não faz commits: trabalha no checkout principal, e o coordenador registra o resultado.
- Conflito na integração volta ao papel dono do arquivo.

## Verificação
- **Rápida**, antes de cada commit: `./scripts/verify.sh quick`.
- **Completa**, no CI a cada push no `main` e antes de cada release: `./scripts/verify.sh full`.
- Se a completa falhar, corrigir vira prioridade e nenhuma tag de versão sai.
- Ao terminar, o agente diz qual nível rodou e o resultado.

O conteúdo de cada nível está em [010](010-qualidade-e-observabilidade.md).

Teste que esgota recursos roda só em container com limites de memória (sem swap extra), CPU e processos, para sozinho em uma quantidade definida e não usa recurso que escape desses limites, como IPC System V sem `sysctls`. Container privilegiado ou com acesso à máquina é proibido. Um teste assim já afetou outro projeto na mesma máquina.

## Fila de tarefas
`tasks/` fica fora do Git e só existe no checkout principal. Só o coordenador escreve na fila; ele passa a cada agente o texto completo da tarefa.

1. O coordenador escolhe uma tarefa `aberta` cujas dependências já foram concluídas. Dependência concluída é a que não tem mais arquivo em `tasks/`.
2. Marca `em-andamento`, preenche `responsavel` e delega.
3. O agente altera apenas os arquivos listados na tarefa e as pastas do seu papel, e cita o ID no commit, como `feat(cache): ... (task 012)`.
4. Depois de integrar, o coordenador atualiza o `CHANGELOG.md` e remove o arquivo da tarefa.
5. Problema encontrado no caminho é relatado pelo agente e vira tarefa nova.

## Definition of Done
- [ ] Código implementado conforme a spec.
- [ ] Testes que cobrem a mudança escritos e passando.
- [ ] Formatação e lint limpos; verificação rápida aprovada. Enquanto `scripts/verify.sh` não existir, valem `cargo fmt --check`, `cargo clippy` e `cargo test`.
- [ ] Spec atualizada, se o comportamento mudou.
- [ ] Documentação de uso atualizada, quando aplicável.
- [ ] `CHANGELOG.md` atualizado e arquivo da tarefa removido, pelo coordenador, na integração.

## Autonomia
O desenvolvimento até a versão 1.0.0 é automático: nenhum agente para e pergunta. Diante de dúvida, o agente segue a spec; se ela não responder, escolhe a opção reversível mais simples e registra em uma ADR o que for significativo.

Autorizado sem confirmação, apenas neste projeto:
- commits e push no `main` de `patrickbrandao/white-label-mcp`, tags e releases;
- publicação de imagens em `ghcr.io/patrickbrandao/white-label-mcp` e `docker.io/tmsoftbrasil/white-label-mcp`;
- alteração das specs, com ADR quando mudar uma decisão;
- instalação de ferramentas de desenvolvimento por Homebrew, rustup, cargo ou npm, quando necessárias.

Nunca permitido:
- reescrever o histórico do `main` ou mover e apagar tags de versão já publicadas;
- publicar com a verificação completa reprovada;
- afrouxar um teste, uma meta ou uma regra de segurança só para aprovar a verificação;
- tocar em containers, imagens, volumes, repositórios ou pastas de outros projetos;
- ler, exibir ou copiar credenciais, ou alterar contas e permissões;
- quebrar compatibilidade depois da 1.0.0.

Impedimento externo, como credencial expirada ou serviço fora do ar: tentar de novo com intervalo, seguir com o que não depende dele e registrar no relatório final.

## Monitor dos padrões MCP
Uma vez por semana, compara as fontes listadas em [docs/padroes-mcp.md](../docs/padroes-mcp.md) com a última leitura. Havendo mudança, relata o que mudou e o impacto, e o coordenador cria a tarefa. Não altera specs nem código.

## Decisões relacionadas
- [0012](decisions/0012-trabalho-direto-no-main.md), [0014](decisions/0014-execucao-automatica.md)
