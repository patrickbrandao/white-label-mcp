# Changelog

Formato [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/), com versões [SemVer](https://semver.org/lang/pt-BR/).

## [Não lançado]
### Segurança
- O nome na URL precisa ser idêntico ao da pasta. Em volumes que não diferenciam maiúsculas, como os do Docker Desktop no macOS, outra grafia do nome abria um servidor protegido por alguns segundos quando o `server.yaml` sumia. Afeta a 0.1.1.
- Um `server.yaml` lido no meio da gravação podia abrir o servidor sem token por até um intervalo de atualização, quando o relógio do arquivo estava adiantado, como no Docker Desktop. Afeta a 0.1.1.
- Um token digitado no lugar errado em `server.json` ou `server.yaml` não aparece mais no log.
- Trocar ou retirar um token encerra os canais de eventos abertos com o token antigo.
- Ao atingir `WLM_SESSION_MAX`, sai uma sessão do cliente que tem mais sessões, e não a de outro cliente.

### Alterado
- `WLM_CACHE_MAX_BYTES` menor que 512 KiB funciona sem ajustar também `WLM_CACHE_MAX_FILE`.
- `TRUSTED_PROXIES` recusa faixas IPv4 escritas em IPv6 com prefixo menor que 96, que cobririam endereços demais.

### Corrigido
- Um número inteiro grande escrito com fração, como `9007199254740991.0`, chega à tool com o valor exato.

### Adicionado
- Teste de resistência de 1 hora, com os três tipos de cliente, tools e arquivos que mudam.
- Testes com entradas aleatórias (fuzzing) para mensagens, definições, cabeçalhos de IP e comandos.
- Busca semanal de vulnerabilidades nas imagens publicadas e nas dependências.

## [0.1.1] - 2026-12-27
Primeira versão com imagens publicadas, para uso inicial.

### Adicionado
- Servidor MCP que publica o conteúdo de uma pasta: tools, prompts, resources, skills e instruções. Um servidor por container ou vários, um por subpasta.
- Protocolo MCP nas versões 2026-07-28, 2025-11-25, 2025-06-18, 2025-03-26 e 2024-11-05, por Streamable HTTP e HTTP+SSE.
- Tools em qualquer linguagem, declaradas em YAML ou JSON e executadas sem shell, com limites de tempo, de saída e de execuções simultâneas, e fila por cliente.
- Cache em memória, com teto, atualização sem reiniciar e liberação por ociosidade.
- Token por container ou por servidor, protegido contra leitura pelas tools, conferência de `Origin` e IP real do cliente atrás de proxy.
- Log em JSON, sem tokens, parâmetros nem saídas, e métricas Prometheus opcionais.
- Imagens mínima e completa (Python e Node), para amd64 e arm64, com raiz somente leitura e sem privilégios.
- `docker-compose.yml` com limites de CPU, memória, processos e pastas temporárias, sem swap extra.
- README com roteiro até a primeira tool e guias de uso em `docs/`.

### Limitações conhecidas
- A extensão de skills do MCP ainda é experimental e pode mudar.
- Clientes atrás do mesmo NAT dividem os limites por cliente.
- Uma tool lê as pastas de todos os servidores do mesmo container. Para isolar clientes, use um container para cada um.

## [0.1.0] - 2026-12-27
Versão sem imagens: a publicação falhou depois da verificação. O conteúdo saiu na 0.1.1.
