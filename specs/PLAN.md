# Plano do projeto

Status: aprovado em 2026-12-27

As fases são sequenciais; dentro de cada uma, as frentes indicadas rodam em paralelo. As tarefas de uma fase são criadas quando a anterior termina.

## Fase 1 — Fundação
- **Objetivo:** projeto que compila, é verificado e sobe em container, ainda sem MCP.
- **Specs:** 001, 002, 003, 009, 010.
- **Depende de:** autorização humana para instalar o Rust, iniciar o Git e criar o repositório no GitHub.
- **Frentes:** `infra` cria o esqueleto. Depois, em paralelo: configuração, imagem e verificação com CI (`infra`), e estrutura dos testes de integração (`revisor`).
- **Critério de saída:**
  - [ ] A imagem mínima sobe com raiz somente leitura e responde em `/healthz`.
  - [ ] As variáveis de 003 são validadas, com testes.
  - [ ] `verify.sh quick` e `full` rodam, e o CI roda a completa a cada push.

## Fase 2 — Protocolo e conteúdo
- **Objetivo:** um cliente de qualquer versão atendida se conecta e recebe as instruções, prompts e resources.
- **Specs:** 003, 004, 005, 007 (prompts e resources), 008 (`Origin` e IP).
- **Depende de:** fase 1.
- **Frentes em paralelo:**
  - `protocolo`: mensagens, Streamable HTTP novo e antigo, sessões e HTTP+SSE;
  - `conteudo`: descoberta de servidores, leitura, validação e cache;
  - `revisor`: suíte de conformidade e testes do HTTP+SSE.
- **Antes de abrir as frentes:** definir em `src/` a interface entre protocolo e conteúdo.
- **Critério de saída:**
  - [ ] Conformidade aprovada nos cenários de ciclo de vida, prompts e resources, nas quatro versões da suíte.
  - [ ] Ciclo HTTP+SSE completo nos testes próprios.
  - [ ] Os dois modos funcionam, com autodetecção.
  - [ ] Critérios de aceite de 005 atendidos.

## Fase 3 — Tools, skills e acesso
- **Objetivo:** produto completo em funções.
- **Specs:** 006, 007 (skills), 008.
- **Depende de:** fase 2.
- **Frentes em paralelo:**
  - `conteudo`: execução de tools e skills;
  - `protocolo`: token, limite por IP e fila;
  - `infra`: métricas e imagem completa.
- **Critério de saída:**
  - [ ] Critérios de aceite de 006, 007 e 008 atendidos.
  - [ ] Conformidade aprovada em todos os cenários aplicáveis.

## Fase 4 — Versão 0.1.0
- **Objetivo:** primeira versão pública.
- **Specs:** 000, 009, 010.
- **Depende de:** fase 3.
- **Frentes em paralelo:**
  - `revisor`: teste de carga, README e guias em `docs/`;
  - `infra`: publicação nos dois registros;
  - `protocolo` e `conteudo`: ajustes que o teste de carga indicar.
- **Critério de saída:**
  - [ ] Critérios de aceite do MVP em 000 atendidos.
  - [ ] Valores de 0013 marcados "antes da versão 0.1.0" revistos.
  - [ ] Publicação autorizada pelo humano.
