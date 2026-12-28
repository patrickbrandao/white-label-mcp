# Julga o teste de resistência (specs/010, RF-24). Entradas, todas listas:
#   $events     o que o gerador escreveu (ver endurance.rs)
#   $samples    as medidas de dentro do container do servidor (ver endurance.sh)
#   $log        os eventos do log do servidor, menos os de requisição
#   $container  o estado final do container
# Limites: $rate, $p95, $growth (em %) e $cache (em bytes).

def of_type($type): map(select(.type == $type));
def median: sort | if length == 0 then null else .[(length - 1) / 2 | floor] end;
def round1: . * 10 | round / 10;
def counts: to_entries | map(.value) | add // 0;

($events | of_type("plan") | first) as $plan
| ($events | of_type("total") | last) as $total
| ($events | of_type("rest")) as $rests
| if $plan == null or $total.requests == null then
    {result: "reprovado",
     failures: ["o gerador não terminou" + ($total.error_samples // [] | map(": " + .) | join(""))]}
  else

# Uma medida conta se foi feita durante a carga, depois do aquecimento.
def place: (.t - $plan.start) as $time
  | ($time / $plan.cycle | floor) as $cycle
  | . + {cycle: $cycle, in_load: ($time - $cycle * $plan.cycle < $plan.cycle - $plan.pause)};
def measured: map(place
  | select(.in_load and .cycle >= $plan.warm_cycles and .cycle < $plan.warm_cycles + $plan.cycles));

($samples | map(. + {in_use: (.anon + .kernel + .sock)}) | measured) as $server
| ($events | of_type("tick") | measured) as $ticks
| ($events | of_type("window") | map(select(.cycle >= $plan.warm_cycles))) as $windows

# O começo e o fim são ciclos inteiros, um quarto da medição de cada lado. Assim
# os dois têm os mesmos momentos do ciclo, e um valor isolado não pesa.
| ([$plan.cycles / 4 | floor, 1] | max) as $size
| def part($first): map(select(.cycle >= $plan.warm_cycles + $first
      and .cycle < $plan.warm_cycles + $first + $size));
  def trend($field):
    { start: (part(0) | map(.[$field]) | median),
      middle: (part(($plan.cycles - $size) / 2 | floor) | map(.[$field]) | median),
      end: (part($plan.cycles - $size) | map(.[$field]) | median),
      max: (map(.[$field]) | max) }
    | . + {growth_percent:
        (if (.start // 0) > 0 and .end != null then (.end / .start - 1) * 100 | round1 else null end)};
  def at_rest($when; $field): ($rests | map(select(.when == $when)) | first) as $rest
    | $samples | map(select($rest != null and .t >= $rest.from and .t <= $rest.to)
      | . + {in_use: (.anon + .kernel + .sock)} | .[$field]) | median;

{ memory_in_use: ($server | trend("in_use")),
  memory_rss: ($server | trend("rss")),
  memory_rss_anon: ($server | trend("rss_anon")),
  descriptors: ($server | trend("descriptors")),
  processes: ($server | trend("processes")),
  threads: ($server | trend("threads")),
  sessions: ($ticks | trend("sessions")),
  connections: ($ticks | trend("connections")),
  cache_bytes: ($ticks | trend("cache_bytes")),
  requests_per_second: ($ticks | trend("requests_per_second"))
} as $values
| ($windows | {requests: (map(.requests) | add // 0), seconds: (map(.seconds) | add // 0)}
    | if .seconds > 0 then .requests / .seconds | round1 else 0 end) as $measured_rate
| ($windows | map(.latency_ms.p95 // empty) | max) as $worst_p95
| (["in_use", "rss_anon", "descriptors", "processes"]
    | map({(.): {before: at_rest("before"; .), after: at_rest("after"; .)}}) | add) as $rest

# Um arquivo quebrado de propósito gera um erro no log, e só ele. Os dois avisos
# da partida são da configuração do teste: sem token e com métricas na rede.
| ($log | map(select((.level == "error" or .level == "warn")
    and .event != "metrics_exposed" and .event != "access_open"))) as $alerts
| ($alerts | map(select(tostring | contains("zz-muda-")))) as $broken_alerts
| ($alerts | map(select(tostring | contains("zz-muda-") | not))) as $other_alerts
| ($total.changes["arquivo quebrado, com a versão anterior mantida"] // 0) as $broken

# Um processo que terminou some em cerca de 10 ms. O mesmo, em duas medidas
# seguidas, ficou sem ser recolhido.
| ([$samples | .[:-1], .[1:] | map(.zombies)] | transpose
    | map(.[0] - (.[0] - .[1])) | add // [] | unique) as $zombies

| def growth($name; $value; $margin):
    if $value.start == null or $value.end == null then "medição incompleta: \($name)"
    elif $value.end > $value.start * (1 + $growth / 100) + $margin then
      "\($name): de \($value.start) para \($value.end), crescimento acima de \($growth)%"
    else empty end;
  def fail_if($condition; $text): if $condition then $text else empty end;
  # O que o teste precisa ter feito para o resultado valer.
  def too_few($what; $have; $need):
    fail_if($have < $need; "medição incompleta: \($what): \($have), e o mínimo é \($need)");
[
  fail_if($total.errors > 0; "\($total.errors) erro(s) na carga: \($total.error_samples | join("; "))"),
  fail_if($total.completed | not; "a carga parou por excesso de erros"),
  growth("memória em uso, em bytes"; $values.memory_in_use; 0),
  growth("memória do processo, em bytes"; $values.memory_rss_anon; 0),
  # Contagens pequenas oscilam com o sorteio; a margem é para elas.
  growth("descritores"; $values.descriptors; 10),
  growth("sessões"; $values.sessions; 10),
  growth("conexões"; $values.connections; 10),
  growth("processos"; $values.processes; 2),
  growth("threads"; $values.threads; 2),
  fail_if(($rest.descriptors.after // 1e9) > ($rest.descriptors.before // 0) + 3;
    "descritores em repouso: \($rest.descriptors.before) antes da carga e \($rest.descriptors.after) depois"),
  fail_if(($rest.processes.after // 1e9) > ($rest.processes.before // 0);
    "processos em repouso: \($rest.processes.before) antes da carga e \($rest.processes.after) depois"),
  fail_if($zombies != []; "\($zombies | length) processo(s) zumbi"),
  fail_if($container.oom_killed; "faltou memória no container"),
  fail_if($container.running | not; "o servidor caiu, com o código \($container.exit_code)"),
  fail_if($container.restarts > 0; "o servidor reiniciou \($container.restarts) vez(es)"),
  ([$samples[].oom_kills] | max // 0
    | fail_if(. > 0; "\(.) processo(s) encerrado(s) por falta de memória")),
  fail_if($worst_p95 == null or $worst_p95 >= $p95;
    "p95 de \($worst_p95) ms em uma janela; a meta é menos de \($p95) ms"),
  fail_if($measured_rate < $rate; "\($measured_rate) req/s de conteúdo, abaixo de \($rate)"),
  fail_if(($values.cache_bytes.max // 0) > $cache; "o cache passou do teto: \($values.cache_bytes.max) bytes"),
  fail_if(($broken_alerts | length) > $broken;
    "\($broken_alerts | length) alertas no log para \($broken) arquivo(s) quebrado(s)"),
  fail_if($other_alerts != [];
    "\($other_alerts | length) alerta(s) inesperado(s) no log: \($other_alerts[0] | tostring)"),
  (($plan.cycle - $plan.pause) * $plan.cycles / 2 * 0.8 | floor) as $need
    | too_few("medidas do servidor"; $server | length; $need),
      too_few("leituras das métricas"; $ticks | length; $need),
      too_few("bytes em cache"; $values.cache_bytes.max // 0; $cache * 0.8 | floor),
      too_few("tipos de troca de arquivo"; $total.changes | length; 5),
      too_few("trocas de arquivo"; $total.changes | counts; 5 * $plan.cycles),
      too_few("tipos de encerramento de cliente"; $total.clients | length; 3),
      too_few("repousos"; $rests | length; 2)
] as $failures

| {result: (if $failures == [] then "aprovado" else "reprovado" end),
   failures: $failures,
   seconds: {warm_up: ($plan.cycle * $plan.warm_cycles), measured: ($plan.cycle * $plan.cycles),
     cycle: $plan.cycle, pause: $plan.pause},
   compared_cycles: $size,
   values: $values,
   at_rest: $rest,
   memory_peak: ([$samples[].peak] | max),
   limit_hits: ([$samples[].limit_hits] | max),
   requests_per_second: $measured_rate,
   worst_window: ($windows | max_by(.latency_ms.p95 // 0)),
   requests: $total.requests, requests_total: ($total.requests | counts),
   changes: $total.changes, slowest_change_ms: $total.slowest_change_ms,
   notices: $total.notices, expected_errors: $total.expected_errors, clients: $total.clients,
   broken_files_in_log: ($broken_alerts | length),
   idle_releases: ([$events | of_type("tick")[].idle_releases] | max),
   tools_latency_ms: $total.tools_latency_ms,
   errors: $total.errors, container: $container}
  end
