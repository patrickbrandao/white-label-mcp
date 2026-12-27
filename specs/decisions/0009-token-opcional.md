# 0009 — Token opcional, global e por servidor

Status: aceita
Data: 2026-12-27

## Contexto
OAuth ficou fora do MVP. Quem acessa o servidor pode executar as tools.

## Decisão
Token Bearer opcional. O global é conferido primeiro e vale para todos os servidores do container; se ausente ou diferente, confere-se o do `server.json/yaml`, que pode vir de arquivo, variável de ambiente ou valor direto.

Sem nenhum token, o servidor fica aberto e registra um aviso.

## Alternativas consideradas
- Token obrigatório, com acesso aberto só por declaração explícita. Era a recomendação da entrevista.
- Sem autenticação, com a proteção a cargo do proxy.
- Token do servidor substituindo o global.

## Consequências
- Começar é mais fácil, e expor um servidor sem querer também. O README deve tratar disso com destaque.
- O token global funciona como chave mestra.
- Valor direto no arquivo pode vazar pelo Git ou ser lido por uma tool. O servidor avisa no log.
