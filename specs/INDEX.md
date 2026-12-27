# Índice de especificações

| Arquivo | Título | Escopo | Depende de | Status |
|---|---|---|---|---|
| [000-visao-geral.md](000-visao-geral.md) | Visão geral | Produto, metas e escopo | — | aprovada |
| [001-arquitetura.md](001-arquitetura.md) | Arquitetura | Módulos, fluxo, falhas e stack | 000 | aprovada |
| [002-organizacao-do-trabalho.md](002-organizacao-do-trabalho.md) | Organização do trabalho | Papéis, Git, tarefas e escalonamento | 000, 001 | aprovada |
| [003-pasta-e-configuracao.md](003-pasta-e-configuracao.md) | Pasta e configuração | Formato dos arquivos, modos e variáveis | 000, 001 | aprovada |
| [004-protocolo-e-transportes.md](004-protocolo-e-transportes.md) | Protocolo e transportes | Versões do MCP, rotas, sessões e SSE | 001, 003 | aprovada |
| [005-cache-e-atualizacao.md](005-cache-e-atualizacao.md) | Cache e atualização | Leitura, limites, atualização e ociosidade | 003, 004 | aprovada |
| [006-execucao-de-tools.md](006-execucao-de-tools.md) | Execução de tools | Declaração, comando, ambiente e limites | 003, 004, 008 | aprovada |
| [007-prompts-resources-skills.md](007-prompts-resources-skills.md) | Prompts, resources e skills | Publicação de conteúdo | 003, 004, 005 | aprovada |
| [008-acesso-ip-e-limites.md](008-acesso-ip-e-limites.md) | Acesso, IP e limites | Token, Origin e IP real do cliente | 003, 004 | aprovada |
| [009-imagens-e-distribuicao.md](009-imagens-e-distribuicao.md) | Imagens e distribuição | Variantes, tags, compose e versões | 001, 003 | aprovada |
| [010-qualidade-e-observabilidade.md](010-qualidade-e-observabilidade.md) | Qualidade e observabilidade | Verificação, carga, CI, logs e métricas | 001, 002, 004, 005, 006 | aprovada |

Status possíveis: rascunho, aprovada, substituída. Só uma spec aprovada autoriza implementação.

Complementos: [Plano](PLAN.md) e [Histórico de decisões](decisions/HISTORY.md).
