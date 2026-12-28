# Padrões MCP acompanhados

Mantido pelo papel `monitor-mcp`. Registra as fontes oficiais e o que foi visto na última leitura, para comparar com a seguinte.

Última leitura: 2026-12-27.

## Situação

| Item | Valor na última leitura |
|---|---|
| Versão mais recente da especificação | 2026-07-28, sem versão candidata posterior |
| Correções na 2026-07-28 depois da publicação | Sem errata formal; o texto e o schema recebem correções diretas, a última em 2026-12-25 ([#3687](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3687) e [#3688](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3688)) |
| `arguments` em `tools/call`, no [schema](https://github.com/modelcontextprotocol/modelcontextprotocol/blob/main/schema/2026-07-28/schema.json) da 2026-07-28 | Opcional e do tipo `object`; `null` não é válido. O exemplo oficial responde `-32602` quando não é objeto |
| Próxima versão da especificação | [Prevista para 2027-03-30](https://modelcontextprotocol.io/development/roadmap), com [escopo congelado em 2027-01-15](https://voting.modelcontextprotocol.io/p/releases/2027-03-30) e betas dos SDKs em 2027-02-13. Sem versão candidata. SEPs previstos que tocam o protocolo: [#3498](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/3498) (modelo de dados separado do transporte, sem mudar as mensagens) e [#2792](https://github.com/modelcontextprotocol/modelcontextprotocol/pull/2792) (idioma preferido, opcional), ambos aceitos e ainda não integrados |
| [Rascunho](https://modelcontextprotocol.io/specification/draft/changelog) posterior à 2026-07-28 | Só mudanças menores: `outputSchema` não vale para resultado com `isError: true`; `resources.listChanged` cobre também modelos de URI; versão do documento de metadados de cliente OAuth; correções de schema em elicitation, sampling, roots e `JSONValue` |
| HTTP+SSE | Obsoleto, ainda presente na 2026-07-28 e no [rascunho](https://modelcontextprotocol.io/specification/draft/deprecated). Pode ser removido três meses depois de o SEP-2596 virar Final, o que ocorreu em [2026-06-03](https://github.com/modelcontextprotocol/modelcontextprotocol/commits/main/docs/seps/2596-spec-feature-lifecycle-and-deprecation.mdx); portanto, desde 2026-09-03. Nenhuma remoção anunciada |
| Extensão de skills (SEP-2640) | SEP Final; especificação no estágio Beta desde 2026-10-29, que admite mudanças incompatíveis ([ext-skills #161](https://github.com/modelcontextprotocol/ext-skills/pull/161)), com [destino ainda não declarado](https://modelcontextprotocol.io/extensions/overview) (Stable ou núcleo); suporte em clientes em implantação |
| Formato da extensão de skills | `skills/list`, `skills/get` e `resources/directory/read` (opcional, por `directoryRead`); entrada com `uri`, `frontmatter` e `resources`; digest `sha256:` com 64 hexadecimais minúsculos; até 512 arquivos e 16 MiB por skill. [Texto](https://github.com/modelcontextprotocol/ext-skills/blob/main/specification/beta/skills.mdx) sem alteração desde 2026-10-29 |
| Propostas abertas na extensão de skills | [#188](https://github.com/modelcontextprotocol/ext-skills/pull/188): o cliente passa a anunciar a extensão; o servidor não deve recusar quem não anuncia. [#142](https://github.com/modelcontextprotocol/ext-skills/pull/142): só obrigações do host |
| Suíte de conformidade | v0.2.0, de 2026-12-17, também a `latest` no npm; nenhum commit posterior no `main` |
| SDK Rust `rmcp`, usado nos testes | 3.17.0, de 2026-12-22 |
| Outros SDKs oficiais | TypeScript 2.6.0, de 2026-12-17, e Python 2.4.1, de 2026-12-21. Os dois já têm suporte à extensão de skills, o do Python provisório |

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
- SDK TypeScript: https://github.com/modelcontextprotocol/typescript-sdk/releases
- SDK Python: https://github.com/modelcontextprotocol/python-sdk/releases
- Mudanças do rascunho: https://modelcontextprotocol.io/specification/draft/changelog
- Recursos obsoletos no rascunho: https://modelcontextprotocol.io/specification/draft/deprecated
- Roteiro e próxima versão: https://modelcontextprotocol.io/development/roadmap
- SEPs: https://modelcontextprotocol.io/seps
- Estágio das extensões: https://modelcontextprotocol.io/extensions/overview
- Texto da extensão de skills: https://github.com/modelcontextprotocol/ext-skills/blob/main/specification/beta/skills.mdx

## Histórico de leituras

| Data | Resultado |
|---|---|
| 2026-12-27 | Leitura inicial, feita ao escrever as specs |
| 2026-12-27 | Início da fase 1: as 14 fontes abriram; nenhuma mudança em relação à situação registrada |
| 2026-12-27 | Início da fase 3, segunda leitura de acompanhamento do dia: as 14 fontes abriram; nenhuma mudança em relação à situação registrada. Lidas também as páginas de tools das cinco versões atendidas |
| 2026-12-27 | Abertura da fase 4: as 14 fontes abriram; nenhuma versão nova da especificação, da suíte ou do `rmcp`. Passam a constar da situação três fatos anteriores a esta leitura e ainda não registrados: as correções diretas na 2026-07-28, o estágio Beta da extensão de skills e o tipo de `arguments`. Das correções na 2026-07-28, foram abertas #3516, #3586, #3687 e #3688; das demais, só os títulos |
| 2026-12-27 | Fase 5, leitura final antes da 1.0.0: as 14 fontes abriram; nenhuma mudança de versão, de suíte, de `rmcp` ou do texto da extensão de skills. Passam a constar da situação fatos anteriores a esta leitura e ainda não registrados: a próxima versão prevista para 2027-03-30, o rascunho, o prazo do HTTP+SSE, o formato e as propostas da extensão de skills e os SDKs TypeScript e Python. Oito fontes novas na lista. Lidos só em parte: commits (primeira página), SEP-2640 (início) e os PRs, por resumo da página. Próxima leitura relevante: depois de 2027-01-15, com o escopo da próxima versão congelado |
