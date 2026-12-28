# Histórico de decisões

| ADR | Assunto | Status |
|---|---|---|
| [0001](0001-decisoes-iniciais.md) | Nome, público, metas, licença, registros, idioma e tópicos pulados | aceita |
| [0002](0002-linguagem-rust.md) | Rust como linguagem, com a comparação com Go | aceita |
| [0003](0003-protocolo-proprio.md) | Protocolo MCP próprio sobre axum, com suíte oficial no CI | aceita |
| [0004](0004-versoes-e-transportes.md) | Versões do MCP, sessões e HTTP+SSE atendidos | aceita |
| [0005](0005-modos-de-servidor.md) | Modo único, modo vários e regra da autodetecção | aceita |
| [0006](0006-formato-da-pasta.md) | Formato dos arquivos e precedência entre eles | aceita |
| [0007](0007-cache-sob-demanda.md) | Cache, atualização e liberação por ociosidade | aceita |
| [0008](0008-execucao-de-tools.md) | Execução sem shell, limites e ambiente das tools | aceita |
| [0009](0009-token-opcional.md) | Token opcional e ordem de conferência | aceita |
| [0010](0010-ip-real-do-cliente.md) | IP real atrás de proxy e limite por IP | aceita |
| [0011](0011-publicacao-de-skills.md) | Skills pela extensão oficial e por tools | aceita |
| [0012](0012-trabalho-direto-no-main.md) | Git direto no main, papéis e verificação | aceita; regra de parada substituída por 0014 |
| [0013](0013-detalhes-provisorios.md) | Valores padrão e gatilhos de revisão | aceita; revista antes da 1.0.0 |
| [0014](0014-execucao-automatica.md) | Execução automática até a 1.0.0 e fluxo de publicação | aceita |
| [0015](0015-alinhamento-com-as-fontes-mcp.md) | Ajustes de protocolo e skills após comparar as specs com as fontes MCP | aceita |
| [0016](0016-protecao-das-conexoes.md) | Limites por conexão, teto de conexões e loopback IPv6 confiável | aceita |
| [0017](0017-raiz-ambigua.md) | `server.yaml` na raiz com subpastas de servidor impede a partida em `auto` | aceita |
| [0018](0018-alocador-proprio.md) | Blocos grandes de memória com páginas próprias, no Linux | aceita |

Consulte este índice antes de propor mudança de stack, arquitetura ou processo. Uma decisão aceita só é reaberta diante de um fato novo: cria-se outra ADR a partir de [TEMPLATE.md](TEMPLATE.md), e a anterior é marcada como substituída.
