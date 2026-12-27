# Padrões MCP acompanhados

Mantido pelo papel `monitor-mcp`. Registra as fontes oficiais e o que foi visto na última leitura, para comparar com a seguinte.

Última leitura: 2026-12-27.

## Situação

| Item | Valor na última leitura |
|---|---|
| Versão mais recente da especificação | 2026-07-28, sem versão candidata posterior |
| Correções na 2026-07-28 depois da publicação | Sem errata formal; o texto e o schema recebem correções diretas, a última em 2026-12-25 ([#3687](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3687) e [#3688](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3688)) |
| `arguments` em `tools/call`, no [schema](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/schema/2026-07-28/schema.json) da 2026-07-28 | Opcional e do tipo `object`; `null` não é válido. O exemplo oficial responde `-32602` quando não é objeto |
| Extensão de skills (SEP-2640) | SEP Final; especificação no estágio Beta desde 2026-10-29, que admite mudanças incompatíveis ([ext-skills #161](https://github.com/modelcontextprotocol/ext-skills/pull/161)); suporte em clientes em implantação |
| Suíte de conformidade | v0.2.0, de 2026-12-17 |
| SDK Rust `rmcp`, usado nos testes | 3.17.0, de 2026-12-22 |

## Fontes
- Especificação 2026-07-28: https://modelcontextprotocol.io/specification/2026-07-28
- Mudanças da 2026-07-28: https://modelcontextprotocol.io/specification/2026-07-28/changelog
- Streamable HTTP: https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http
- Negociação de versão: https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning
- Recursos obsoletos: https://modelcontextprotocol.io/specification/2026-07-28/deprecated
- Transportes da 2025-11-25: https://modelcontextprotocol.io/specification/2025-11-25/basic/transports
- Transportes da 2025-06-18: https://modelcontextprotocol.io/specification/2025-06-18/basic/transports
- Transportes da 2025-03-26: https://modelcontextprotocol.io/specification/2025-03-26/basic/transports
- HTTP+SSE da 2024-11-05: https://modelcontextprotocol.io/specification/2024-11-05/basic/transports
- Extensão de skills: https://modelcontextprotocol.io/extensions/skills/overview
- Formato Agent Skills: https://agentskills.io/specification
- Versões da especificação: https://github.com/modelcontextprotocol/modelcontextprotocol/releases
- Suíte de conformidade: https://github.com/modelcontextprotocol/conformance
- SDK Rust: https://github.com/modelcontextprotocol/rust-sdk/releases

## Histórico de leituras

| Data | Resultado |
|---|---|
| 2026-12-27 | Leitura inicial, feita ao escrever as specs |
| 2026-12-27 | Início da fase 1: as 14 fontes abriram; nenhuma mudança em relação à situação registrada |
| 2026-12-27 | Início da fase 3, segunda leitura de acompanhamento do dia: as 14 fontes abriram; nenhuma mudança em relação à situação registrada. Lidas também as páginas de tools das cinco versões atendidas |
| 2026-12-27 | Abertura da fase 4: as 14 fontes abriram; nenhuma versão nova da especificação, da suíte ou do `rmcp`. Passam a constar da situação três fatos anteriores a esta leitura e ainda não registrados: as correções diretas na 2026-07-28, o estágio Beta da extensão de skills e o tipo de `arguments`. Das correções na 2026-07-28, foram abertas #3516, #3586, #3687 e #3688; das demais, só os títulos |
