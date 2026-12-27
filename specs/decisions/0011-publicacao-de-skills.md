# 0011 — Skills pela extensão oficial e por tools

Status: aceita
Data: 2026-12-27

## Contexto
A extensão `io.modelcontextprotocol/skills` (SEP-2640) é Final, mas a [documentação oficial](https://modelcontextprotocol.io/extensions/skills/overview) avisa que o suporte em SDKs e clientes ainda está sendo implementado.

## Decisão
Publicar pela extensão e também por duas tools automáticas, `list_skills` e `read_skill`, que podem ser desligadas.

## Alternativas consideradas
- Só a extensão: skills invisíveis em clientes sem suporte.
- Só tools: fora do padrão oficial.

## Consequências
- Funciona em qualquer cliente que use tools.
- Clientes com suporte à extensão veem as skills duas vezes, a menos que as tools sejam desligadas.
- A extensão exige digest de cada arquivo, o que obriga a ler todos na primeira listagem.
