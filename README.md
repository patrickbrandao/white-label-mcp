# white-label-mcp

Servidor MCP em container que publica, via HTTP, o conteúdo de uma pasta montada: tools, skills, prompts e resources, sem escrever código de servidor.

**Estado:** em desenvolvimento. O container já sobe, valida a configuração e responde em `/healthz`, mas ainda não fala MCP nem lê o conteúdo da pasta. Não há imagem publicada.

## Como vai funcionar
1. Você cria uma pasta com os arquivos do servidor.
2. Sobe o container com essa pasta montada.
3. Conecta o cliente MCP à URL do container.

Uma pasta pode ser um servidor, em `/mcp`, ou conter vários, um por subpasta, em `/<pasta>/mcp`. O formato dos arquivos está em [Pasta e configuração](specs/003-pasta-e-configuracao.md).

## Atenção à segurança
O token de acesso é opcional. Sem ele, qualquer pessoa que alcance o servidor pode executar as tools publicadas. Veja [Acesso, IP e limites](specs/008-acesso-ip-e-limites.md).

## Navegação
- [Índice de especificações](specs/INDEX.md)
- [Plano](specs/PLAN.md)
- [Decisões](specs/decisions/HISTORY.md)
- [Documentação](docs/README.md)
- [Regras para agentes](AGENTS.md)
- [Histórico de mudanças](CHANGELOG.md)

## Licença
[Apache 2.0](LICENSE)
