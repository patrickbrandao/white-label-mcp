# Changelog

Formato [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/), com versões [SemVer](https://semver.org/lang/pt-BR/).

## [Não lançado]
### Adicionado
- Estrutura documental inicial.
- Especificações 000 a 010, aprovadas, plano em cinco fases e ADRs 0001 a 0016.
- Execução automática até a 1.0.0 e publicação ensaiada no GHCR e no Docker Hub.
- Esqueleto do servidor: `/healthz`, log JSON, encerramento limpo e subcomando `healthcheck`.
- Verificação em dois níveis: `scripts/verify.sh quick` e `full`, com etapas em paralelo.
- Configuração por variáveis de ambiente, com validação e limites.
- Base dos testes de integração e execução da suíte oficial de conformidade 0.2.0.
- Imagem Docker mínima, para amd64 e arm64, com raiz somente leitura e sem privilégios.
- CI no GitHub Actions com a verificação completa a cada push no `main`.
- Proteção das conexões: limites de cabeçalho, prazos de leitura e escrita e `WLM_CONNECTION_MAX`.
- Protocolo MCP nas cinco versões, Streamable HTTP, HTTP+SSE, sessões e avisos de mudança.
- Leitura da pasta nos modos único e vários, com cache, atualização e liberação por ociosidade.
- IP real do cliente, `Origin` e token.
- Log de cada requisição, sem parâmetros, conteúdo nem segredos.
- Execução de tools em qualquer linguagem, sem shell, com tempo limite, limite de saída e ambiente controlado.
- Limite de tools simultâneas por cliente e no container, com fila.
- Métricas Prometheus opcionais, em endereço separado.
- Imagem completa, com Python e Node.
- Proteção dos tokens contra leitura pelas tools.
- Tetos no compose para `/tmp`, `/run`, `/dev/shm` e IPC System V, para uma tool não esgotar a memória.
- README com roteiro até a primeira tool e guias de uso em `docs/`.
- Publicação automática no GHCR por tag de versão, com cópia conferida para o Docker Hub.
- Teste de carga da imagem mínima, com 200 clientes, 1 núcleo e 32 MB, também no CI.
- Limite de memória do compose sem swap extra.
- Busca de vulnerabilidades nas imagens, com as correções do Alpine aplicadas na construção.
- Decisões principais: Rust, protocolo MCP próprio, cache sob demanda, tools sem shell, token opcional.
