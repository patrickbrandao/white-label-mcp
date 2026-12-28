# 0017 — Raiz ambígua impede a partida

Status: aceita
Data: 2026-12-27
Altera: [0005](0005-modos-de-servidor.md), na autodetecção

## Contexto
A auditoria da fase 5 mostrou que uma raiz com `server.yaml`, com token, e uma subpasta com conteúdo virava modo vários. O arquivo da raiz era ignorado sem aviso, e a subpasta atendia sem token. Quem escreveu o arquivo esperava o contrário.

## Decisão
Em `WLM_MODE=auto`, essa combinação impede a partida, com uma mensagem que pede para definir `WLM_MODE`. Com `WLM_MODE=multi`, os arquivos da raiz são ignorados com aviso. Com `WLM_MODE=single`, as subpastas são ignoradas, como antes.

## Alternativas consideradas
- **Só avisar no log:** o servidor continuaria aberto até alguém ler o aviso.
- **Aplicar o token da raiz às subpastas:** cria uma herança que não existe em nenhum outro campo; `WLM_TOKEN` já cumpre esse papel.
- **Escolher o modo único:** esconderia os servidores das subpastas sem explicação.

## Consequências
- Uma instalação da 0.1.x nessa situação deixa de iniciar até definir `WLM_MODE`. A mudança sai antes da 1.0.0.
