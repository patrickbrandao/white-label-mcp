# 0006 — Formato da pasta montada

Status: aceita
Data: 2026-12-27

## Contexto
O formato da pasta é a interface do produto e precisa ser simples de escrever e revisar.

## Decisão
- Tools em `tools.json/yaml` central e, de forma incremental, em `tools/<nome>.json/yaml`. Para a mesma tool, vale o arquivo de `tools/`.
- Em todo o projeto, JSON vence YAML quando existem os dois, com aviso.
- Prompts em `prompts/<nome>.md`, com cabeçalho YAML.
- Todo arquivo em `resources/` é publicado; `resources.json/yaml` é opcional.
- Identidade em `server.json/yaml`, opcional.
- Instruções em `INSTRUCTIONS.md`.

## Alternativas consideradas
- Só um YAML por tool, uma pasta por tool ou scripts com cabeçalho.
- Resources publicados apenas quando declarados.
- Instruções em `README.md` ou `AGENTS.md`.

## Consequências
- Duas origens para tools exigem regra de precedência e avisos claros.
- Qualquer arquivo deixado em `resources/` fica público a quem acessa o servidor.
- O formato é contrato público: mudá-lo quebra compatibilidade.
