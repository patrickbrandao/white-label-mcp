# 000 — Visão geral

Status: aprovada
Depende de: nenhuma

## Contexto
Publicar um servidor MCP hoje exige escrever e manter código de servidor. O white-label-mcp elimina essa etapa: um container serve, via HTTP, o conteúdo de uma pasta montada. A mesma imagem vira servidores diferentes conforme a pasta que recebe.

## Usuários
Desenvolvedores e pessoal de infra que já usam Docker e linha de comando. Não há administradores nem painel: tudo se configura por arquivos e variáveis de ambiente.

## Requisitos funcionais
- RF-01: publicar tools, skills, prompts e resources a partir dos arquivos da pasta ([003](003-pasta-e-configuracao.md)).
- RF-02: devolver ao cliente o texto de `INSTRUCTIONS.md` como instruções do servidor ([004](004-protocolo-e-transportes.md)).
- RF-03: atender um servidor MCP por container ou vários, um por subpasta ([003](003-pasta-e-configuracao.md)).
- RF-04: atender a versão 2026-07-28 do MCP e as anteriores, incluindo sessões e o transporte HTTP+SSE ([004](004-protocolo-e-transportes.md)).
- RF-05: ler arquivos só quando solicitados e mantê-los em cache na RAM, liberando-a por ociosidade ([005](005-cache-e-atualizacao.md)).
- RF-06: executar tools sem shell, com limites de tempo, saída e simultaneidade ([006](006-execucao-de-tools.md)).
- RF-07: proteger o acesso por token opcional ([008](008-acesso-ip-e-limites.md)).

## Requisitos não funcionais
Medidos com 1 núcleo, sem contar os processos das tools:
- RNF-01: 200 clientes simultâneos com até 32 MB de RAM.
- RNF-02: 300 requisições por segundo de conteúdo em cache, com p95 abaixo de 20 ms.
- RNF-03: com Docker instalado, ir de uma pasta vazia a uma tool funcionando em um cliente MCP em até 5 minutos, seguindo só o README.
- RNF-04: documentação de uso em português.

A prioridade entre alternativas equivalentes é atender mais usuários com menos CPU e RAM.

## Fluxo principal
1. O usuário cria uma pasta com os arquivos do servidor.
2. Sobe o container com a pasta montada.
3. Conecta um cliente MCP à URL do servidor.
4. O cliente lista e usa o conteúdo; mudanças na pasta passam a valer sem reiniciar.

## Restrições
- Sem prazo fixo. Uma pessoa coordena agentes de código.
- Código aberto, licença Apache 2.0.

## Critérios de aceite do MVP
- [x] RF-01 a RF-07 atendidos conforme as specs indicadas. Evidência: critérios de 001 a 008 marcados, cada um com o seu teste.
- [x] RNF-01 e RNF-02 comprovados pelo teste de carga de [010](010-qualidade-e-observabilidade.md). Evidência: CI 52288111897, 330 req/s com p95 de 0,51 a 0,58 ms, sem erro, e pico de 24,4 MB de 32. Na resistência de 1 hora de 2026-12-28, com 200 clientes e tools, 26,3 MB no máximo.
- [x] RNF-03 cronometrado por um agente sem acesso ao código nem às specs, só ao README e à imagem publicada. Evidência: 0.1.1, em 2026-12-27, 37 s até a tool do exemplo responder em um cliente MCP, com o download da imagem. O agente lê e digita quase sem demora; a estimativa dele para uma pessoa é de 3,5 minutos.

## Fora de escopo
- Painel web para criar ou editar conteúdo.
- Proxy de outros servidores MCP.
- Login OAuth, usuários e papéis.
- Catálogo remoto: baixar conteúdo de Git, S3 ou marketplace.
- Documentação em outros idiomas.

## Decisões relacionadas
- [0001](decisions/0001-decisoes-iniciais.md), [0002](decisions/0002-linguagem-rust.md)
