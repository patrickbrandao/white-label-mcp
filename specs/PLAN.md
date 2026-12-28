# Plano do projeto

Status: aprovado em 2026-12-27

As fases são sequenciais; dentro de cada uma, as frentes indicadas rodam em paralelo. As tarefas de uma fase são criadas quando a anterior termina.

## Fase 1 — Fundação
- **Objetivo:** projeto que compila, é verificado e sobe em container, ainda sem MCP.
- **Specs:** 001, 002, 003, 009, 010.
- **Depende de:** nada. Rust, Git, repositório no GitHub e acesso aos dois registros já foram preparados e testados em 2026-12-27.
- **Frentes:** `infra` cria o esqueleto e, em seguida, a verificação. Depois, em paralelo: configuração e imagem (`infra`) e base dos testes de integração (`revisor`). O CI fecha a fase.
- **Critério de saída:**
  - [x] A imagem mínima sobe com raiz somente leitura e responde em `/healthz`.
  - [x] As variáveis de 003 são validadas, com testes.
  - [x] `verify.sh quick` e `full` rodam, e o CI roda a completa a cada push.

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
  - [x] Conformidade aprovada nos cenários aplicáveis de ciclo de vida, transporte, prompts e resources, e testes próprios de 2025-03-26 aprovados. O cenário `server-stateless` depende também de tools em execução e fecha na fase 3.
  - [x] Ciclo HTTP+SSE completo nos testes próprios.
  - [x] Os dois modos funcionam, com autodetecção.
  - [x] Critérios de aceite de 005 atendidos.

## Fase 3 — Tools, skills e acesso
- **Objetivo:** produto completo em funções.
- **Specs:** 006, 007 (skills), 008.
- **Depende de:** fase 2.
- **Frentes em paralelo:**
  - `conteudo`: execução de tools e skills;
  - `protocolo`: token, limite por IP e fila;
  - `infra`: métricas e imagem completa.
- **Critério de saída:**
  - [x] Critérios de aceite de 006, 007 e 008 atendidos.
  - [x] Conformidade aprovada em todos os cenários aplicáveis.

## Fase 4 — Versão 0.1.0
- **Objetivo:** primeira versão pública, para uso inicial. A tag `v0.1.0` não gerou imagens, por falha na publicação; a versão que cumpre a fase é a 0.1.1.
- **Specs:** 000, 009, 010.
- **Depende de:** fase 3.
- **Frentes em paralelo:**
  - `revisor`: teste de carga, README e guias em `docs/`;
  - `infra`: publicação nos dois registros;
  - `protocolo` e `conteudo`: ajustes que o teste de carga indicar.
- **Critério de saída:**
  - [x] Critérios de aceite do MVP em 000 atendidos.
  - [x] Valores de 0013 marcados "antes da versão 0.1.0" revistos.
  - [x] Imagens publicadas nos dois registros, com digests iguais.

## Fase 5 — Versão 1.0.0
- **Objetivo:** software maduro, pronto para produção.
- **Specs:** todas.
- **Depende de:** fase 4.
- **Frentes em paralelo:**
  - `revisor`: auditoria requisito a requisito de todas as specs, guias de implantação e operação;
  - agente independente: revisão de segurança, sem ter participado do código;
  - `infra`: teste de resistência, testes de entrada aleatória (fuzzing) e atualização de dependências;
  - `monitor-mcp`: leitura final das fontes oficiais.
- **Critério de saída:**
  - [x] Todo critério de aceite das specs está marcado, com o teste ou a evidência que o comprova. Evidência: nenhum critério aberto nas specs 000 a 010.
  - [x] Conformidade aprovada em todos os cenários aplicáveis, e testes próprios de 2025-03-26 e do HTTP+SSE aprovados. Evidência: CI 52288111897.
  - [x] Teste de resistência de 1 hora sob carga, sem erro e sem crescimento de RAM acima de 10% após o aquecimento. Evidência: 2026-12-28, commit d536976, 1.263.803 requisições, nenhum erro e memória com 0% de variação. A primeira medição reprovou e levou à ADR 0018.
  - [x] Fuzzing de 10 minutos por alvo (JSON-RPC, YAML/JSON de definição, cabeçalhos de IP e montagem de comando), sem falha. Evidência: 2026-12-28, commit d536976, 26,6 milhões de execuções.
  - [x] Nenhum achado de segurança alto ou crítico em aberto; os demais registrados. Evidência: três revisões por leitura, sem achado alto nem crítico; o único médio, na leitura de `server.yaml`, foi corrigido. Não houve teste de invasão.
  - [x] As imagens publicadas, baixadas dos dois registros, passam pelo roteiro do README nas duas variantes e plataformas. Evidência: `scripts/check-release.sh 1.0.0`, em 2026-12-28, com as oito combinações aprovadas.
  - [x] Valores de 0013 confirmados ou alterados, e nenhuma ADR provisória restante. Evidência: revisão de 2026-12-28 em 0013.
