# 0008 — Execução de tools sem shell

Status: aceita
Data: 2026-12-27

## Contexto
Os parâmetros são escritos por um agente, que pode ser induzido a enviar comandos.

## Decisão
- Processo criado sem shell; cada parâmetro é um argumento separado.
- Limites padrão: 30 s, 128 KB de saída e 30 tools simultâneas por IP, configuráveis por variável de ambiente.
- Nenhuma variável do container é repassada por padrão. A tool pode declarar que herda todas ou algumas. Tokens nunca são repassados.

## Alternativas consideradas
- Exceção com `shell: true` por tool.
- Comando sempre via shell.
- Limite de simultaneidade por servidor ou por container, no lugar do limite por IP.

## Consequências
- Quem precisa de shell escreve um script e o chama.
- Só o limite por IP não protege a máquina: 200 clientes poderiam abrir até 6.000 processos. O teto global está em [0013](0013-detalhes-provisorios.md).
