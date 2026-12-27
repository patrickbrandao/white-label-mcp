# 0007 — Cache em RAM sob demanda

Status: aceita
Data: 2026-12-27

## Contexto
O servidor deve evitar I/O repetido e, ao mesmo tempo, usar o mínimo de RAM.

## Decisão
- Arquivos lidos só quando solicitados e mantidos em RAM.
- Teto global de 16 MB e arquivos de até 512 KB em cache.
- Checagem a cada 30 s enquanto houver uso; monitoramento por avisos do sistema é opcional.
- Após 2 minutos sem requisições, o cache é liberado e o monitoramento para. O próximo uso retoma ambos.
- Todos os valores são configuráveis por variável de ambiente.
- Arquivo inválido tira do ar só o próprio item.

## Alternativas consideradas
- Carregar tudo na inicialização.
- Avisos do sistema como padrão: podem falhar em volumes de rede e no Docker para macOS e Windows.
- Atualizar só ao reiniciar.
- Ociosidade de 10 minutos ou 1 hora.

## Consequências
- Uma mudança pode levar até 30 s para aparecer.
- A primeira requisição após a ociosidade é mais lenta.
- Arquivos acima de 512 KB sempre custam leitura de disco.
