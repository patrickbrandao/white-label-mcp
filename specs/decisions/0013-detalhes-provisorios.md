# 0013 — Detalhes provisórios

Status: aceita (valores revistos em 2026-12-28, antes da versão 1.0.0)
Data: 2026-12-27

## Contexto
A entrevista não cobriu todos os detalhes de que as specs precisam. Os valores abaixo permitem começar e podem mudar sem reabrir as decisões principais.

## Decisão

### Propostos no resumo final da entrevista e aceitos

| Item | Valor | Gatilho de revisão |
|---|---|---|
| Teto global de tools simultâneas | 100 | Teste de carga ou uso real mostrar fila ou falta de memória |
| Rotas do HTTP+SSE | `/sse` e `/<pasta>/sse` | Um cliente real exigir outra rota |
| Troca de modo | Só ao reiniciar | Pedido de usuário com caso concreto |
| Arquivo de ambiente | `.env.example` no Git, `.env` fora | Nenhum previsto |

### Definidos ao escrever as specs e aprovados com elas

| Item | Valor | Motivo | Gatilho de revisão |
|---|---|---|---|
| `Origin` | Sem o cabeçalho, aceita; com ele, só `localhost` ou `WLM_ALLOWED_ORIGINS` | A especificação MCP obriga a validar | Clientes web hospedados se tornarem comuns |
| Fila de tools | 100 chamadas, espera de até o tempo limite da tool; as 50 finais só para clientes sem outra em espera | Absorver picos sem crescer sem limite nem deixar um cliente ocupar tudo | Teste de carga |
| Sessões antigas | 30 min sem uso, até 1.000 | Conter a RAM | Medição do custo por sessão |
| Conexão aberta sem requisições | Não impede liberar a RAM | Clientes deixam conexões abertas por horas | Avisos de mudança se mostrarem tardios |
| Segredo ausente ou `server` inválido | Servidor MCP indisponível, com 503 | Não abrir um servidor protegido por erro | Nenhum previsto |
| Texto iniciado por `-` | Recusado, salvo permissão no parâmetro | Não virar opção do comando | Falsos positivos frequentes |
| Tools automáticas de skills | `list_skills` e `read_skill` | Nomes descritivos | Conflito com clientes |
| Prefixo das variáveis | `WLM_`, exceto `TRUSTED_PROXIES` | Evitar colisão | Antes da versão 0.1.0 |
| Container | Porta 8080, pasta `/data`, UID 10001 | Convenções comuns | Antes da versão 0.1.0 |
| `resources/subscribe` nas versões antigas | Não oferecido | Guardar assinaturas aumenta a RAM por sessão | Um cliente real precisar |
| Memória no compose | 256 MB | Reserva para processos das tools | Uso real |
| Corpo da requisição | 1 MiB | Conter a RAM | Um caso real precisar de mais |

## Revisões

### 2026-12-27, antes da versão 0.1.0
- **Prefixo `WLM_`:** mantido. Todas as variáveis próprias o usam, inclusive as que só o compose lê, e nenhuma colisão apareceu na implementação nem nos guias. `TRUSTED_PROXIES` segue sem prefixo.
- **Porta 8080, pasta `/data` e UID 10001:** mantidos. Funcionaram nas duas variantes e plataformas, com raiz somente leitura e sem privilégios, e no roteiro do README. A porta publicada muda por `WLM_PORT`.

### 2026-12-28, antes da versão 1.0.0
Todos os valores foram mantidos. Os gatilhos da tabela continuam valendo como motivo para uma ADR nova, dentro do que o SemVer permite.

- **Teto de 100 tools, fila de 100 e memória de 256 MB:** o teste de carga e o de resistência não mostraram fila nem falta de memória por causa deles. Com 32 MB e tools pesadas, é preciso baixar `WLM_TOOL_MAX_TOTAL`; o guia de implantação explica a conta.
- **Sessões, 30 minutos e 1.000:** a memória ficou estável com cerca de 180 sessões vivas e centenas abandonadas. Ao faltar espaço, sai uma sessão do cliente que tem mais delas.
- **Conexão parada não impede liberar a RAM:** mantido. Os avisos de mudança chegam na retomada, sem perda nos testes.
- **Corpo de 1 MiB, `Origin` e texto iniciado por `-`:** nenhum caso real pediu outra regra. `Origin` tem ajuste por variável e o `-`, por parâmetro; o corpo é fixo.
- **Rotas, troca de modo só ao reiniciar, `list_skills` e `read_skill`, `resources/subscribe` não oferecido:** a conformidade e os clientes testados não exigiram mudança.
- **Limite do que se sabe:** não houve uso real em produção. Estes valores se apoiam em testes, não em relatos de usuários.

## Alternativas consideradas
Voltar à entrevista para cada item. Todos têm um padrão razoável e reversível antes da primeira versão pública.

## Consequências
Depois da 0.1.0, nomes de variáveis, rotas e formato da pasta passam a ser contrato público, e mudá-los quebra compatibilidade.
