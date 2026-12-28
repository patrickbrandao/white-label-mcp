# Changelog

Formato [Keep a Changelog](https://keepachangelog.com/pt-BR/1.1.0/), com versões [SemVer](https://semver.org/lang/pt-BR/).

## [Não lançado]

## [1.0.0] - 2026-12-28
Primeira versão estável. Variáveis, rotas, formato da pasta, eventos do log e métricas passam a seguir o SemVer; a exceção é a extensão de skills, ainda experimental no próprio MCP.

**Ao vir da 0.1.1:** atualize por causa das correções de segurança. Se a raiz da pasta tem `server.json` ou `server.yaml` e também subpastas de servidores, defina `WLM_MODE` antes: sem ele, o servidor não inicia. Baixe também o `docker-compose.yml` desta versão.

### Segurança
- O nome na URL precisa ser idêntico ao da pasta. Em volumes que não diferenciam maiúsculas, como os do Docker Desktop no macOS, outra grafia do nome abria um servidor protegido por alguns segundos quando o `server.yaml` sumia. Afeta a 0.1.1.
- Um `server.yaml` lido no meio da gravação podia abrir o servidor sem token por até um intervalo de atualização, quando o relógio do arquivo estava adiantado, como no Docker Desktop. Afeta a 0.1.1.
- Um `server.yaml` ou `server.json` regravado no instante da leitura podia abrir o servidor sem token até a checagem seguinte. Afeta a 0.1.1.
- Um token digitado no lugar errado em `server.json` ou `server.yaml` não aparece mais no log.
- Trocar ou retirar um token encerra os canais de eventos abertos com o token antigo.
- Ao atingir `WLM_SESSION_MAX`, sai uma sessão do cliente que tem mais sessões, e não a de outro cliente.

### Alterado
- `Accept` com `q=0` exclui o formato, inclusive com curingas, e a faixa mais específica vence.
- Dentro de uma sessão vale a versão negociada nela: um cabeçalho com outra versão não libera lotes.
- Em `auto`, uma raiz com `server.json` ou `server.yaml` e também subpastas com conteúdo de servidor impede a partida, com uma mensagem que pede `WLM_MODE`. Antes, parte do conteúdo ficava fora do ar sem aviso. Quem usa essa estrutura precisa definir `WLM_MODE` ao atualizar.
- A saída de erro de uma tool tem espaço próprio, de um quarto do limite, e não encobre mais o resultado.
- Tools com nome repetido dentro do arquivo central saem do ar, com erro no log. Antes, valia a primeira.
- No modo vários, arquivos de servidor soltos na raiz geram um aviso no log.
- `WLM_CACHE_MAX_BYTES` menor que 512 KiB funciona sem ajustar também `WLM_CACHE_MAX_FILE`.
- `TRUSTED_PROXIES` recusa faixas IPv4 escritas em IPv6 com prefixo menor que 96, que cobririam endereços demais.

### Corrigido
- Com 32 MB e 200 clientes, o servidor podia ser encerrado por falta de memória quando coincidia com a verificação de saúde do Docker. A RAM dos blocos grandes agora volta ao sistema assim que é liberada, cerca de 5 MB a menos em uso. O preço é cerca de 7% da vazão máxima.
- A RAM do servidor não salta mais 2 MB de uma vez quando o Linux usa páginas gigantes por conta própria.
- Apagar ou trocar um arquivo durante a leitura, com o cache vazio, não causa mais erro interno (`-32603`) nem derruba a lista. Uma skill não é mais publicada sem o `SKILL.md`, e um arquivo JSON em troca não revela o YAML de mesmo nome.
- Depois de um aviso de mudança, a leitura nunca traz a versão antiga. Antes, isso ocorria em cerca de 3% das vezes sob carga.
- Uma mudança feita logo após abrir um canal de eventos não se perde mais.
- Uma sessão com chamada em andamento é a última do cliente a ser encerrada quando falta espaço.
- Pastas com muitos nomes acentuados são conferidas com uma leitura por checagem, e não uma por arquivo.
- Com um teto de cache muito pequeno, o modo `watch` não confere mais a pasta sem parar.
- Uma recusa por excesso de conexões, token, tamanho ou demora chega ao cliente. Antes, ele podia ver só a conexão derrubada.
- Encerrar uma sessão cancela também os itens de lote que ainda não começaram, e uma sessão não vence no meio de um lote.
- No HTTP+SSE, a memória reservada para respostas de tools cobre o tamanho real delas.
- Um número inteiro grande escrito com fração, como `9007199254740991.0`, chega à tool com o valor exato, e zero negativo chega como `0`.
- Uma skill aceita até 512 arquivos e, à parte, até 512 subpastas.
- Links absolutos funcionam quando `WLM_ROOT` é, ele mesmo, um link.
- Um prompt ou resource nunca lido que quebra, ou sem permissão de leitura, sai da lista, com o motivo no log, e um erro que volta depois de corrigido aparece de novo no log.
- Uma pasta sem permissão de observação passa a ser conferida por intervalo, com aviso, em vez de cinco vezes por segundo.

### Adicionado
- Guias com as limitações de segurança, a raiz ambígua, os códigos HTTP de erro e todos os eventos do log.
- Teste de resistência de 1 hora, com os três tipos de cliente, tools e arquivos que mudam.
- Testes com entradas aleatórias (fuzzing) para mensagens, definições, cabeçalhos de IP e comandos.
- Busca semanal de vulnerabilidades nas imagens publicadas e nas dependências.

### Limitações conhecidas
- As da 0.1.1 continuam valendo.
- Não há teto de conexões por cliente: limite-as no proxy. Veja `docs/acesso.md`.
- As imagens não têm assinatura nem SBOM.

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
