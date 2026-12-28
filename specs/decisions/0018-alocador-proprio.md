# 0018 — Blocos grandes de memória com páginas próprias

Status: aceita
Data: 2026-12-28

## Contexto
O teste de resistência de 1 hora reprovou aos 25 minutos: o container de 32 MB ficou sem memória e o servidor foi encerrado. O servidor estava estável, em 23,8 MB. O pico vinha de fora: a cada verificação de saúde, o Docker cria no container um processo que ocupa de 4 a 9 MB por cerca de 7,5 ms.

Cerca de 5 MB do servidor já tinham sido liberados. A musl só devolve uma região quando todos os blocos vizinhos saem, e os buffers de 8 KB das conexões abertas os prendiam.

## Decisão
No Linux, o alocador do processo (`src/memory.rs`) dá páginas próprias a cada bloco de duas páginas ou mais e as devolve na hora. Os blocos menores seguem na musl. A meta de 32 MB e os limites do teste não mudam.

## Alternativas consideradas
- **Aumentar o limite de 32 MB:** esconderia RAM sem uso e abandonaria a meta principal.
- **Tornar a verificação de saúde mais rara:** só adia a coincidência, e todo `docker exec` tem o mesmo custo.
- **Proteger o servidor com `oom_score_adj`:** um processo sem privilégios não pode baixar o próprio valor.
- **Outro alocador pronto (jemalloc, mimalloc):** dependência grande em C, com caches próprios de memória. Não foi medido.
- **Soltar os buffers das conexões ociosas:** renderia mais 1 MB em um protótipo, mas mexe no enquadramento HTTP.

## Consequências
- Com 200 clientes, a memória em uso caiu de 25,1 para 20,4 MB. No pior caso medido, a folga nos 32 MB é de cerca de 2,5 MB.
- A CPU por requisição subiu de 59 para 66 µs, e a vazão máxima caiu de 17.216 para 15.427 req/s, em uma medição de cada.
- O módulo usa `unsafe`, restrito a ele e justificado no arquivo.
- Páginas de 16 ou 64 KB não foram testadas; nelas, o tamanho mínimo sobe junto.
