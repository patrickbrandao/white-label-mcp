# 0010 — IP real e limite por IP

Status: aceita
Data: 2026-12-27

## Contexto
O limite de tools precisa de um critério por cliente. A versão nova do MCP não tem sessões, e atrás de um proxy todos os clientes parecem ter o mesmo IP.

## Decisão
O limite é por IP do cliente. `TRUSTED_PROXIES` define os proxies confiáveis; vazia, confia-se nas faixas privadas. `X-Forwarded-For` é lido da direita para a esquerda, com `X-Real-IP` como reserva. Os logs trazem o IP deduzido e o da conexão.

## Alternativas consideradas
- Limite por servidor MCP ou por container.
- Usar sempre o IP da conexão enquanto `TRUSTED_PROXIES` não for definida.

## Consequências
- Funciona sem configuração atrás de Traefik, Nginx ou Caddy em rede Docker.
- Clientes vindos de rede privada poderiam forjar o IP; nesse caso, `TRUSTED_PROXIES` deve ter o IP exato do proxy.
- Clientes atrás do mesmo endereço público dividem o limite.
