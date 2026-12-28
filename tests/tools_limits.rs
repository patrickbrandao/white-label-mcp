//! Tools simultâneas por IP e no container, fila e espaço das respostas no
//! HTTP+SSE (006 RF-17 e RF-18; 004 RF-29; 007 RF-19).

#[macro_use]
mod common;

use std::{fs, time::Duration};

use common::{
    Metrics, Mode, Server, eventually,
    mcp::{Client, Endpoint, Reply, Session, Sse, message},
    tools::{self, Hold, KILL_LIMIT, Mark, hang_up, output, script, send, succeed},
};
use serde_json::{Value, json};
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

mcp_tests! {
    both_modes: [
        address_has_its_own_limit,
        address_limit_covers_every_transport,
        container_limit_covers_every_address,
        queue_follows_the_order_of_arrival,
        wait_ends_at_the_time_limit,
        cancelled_wait_leaves_the_queue,
        skill_tools_are_outside_the_limits,
        connection_has_space_for_eight_answers,
    ]
    once: [
        thirty_calls_of_one_address_run_by_default,
        headers_of_untrusted_peers_do_not_raise_the_limit,
        full_queue_refuses_at_once,
        servers_share_the_container_limits,
        detached_processes_count_in_the_limits,
        large_output_limit_does_not_block_http_sse,
    ]
}

/// O mesmo servidor, visto por um cliente atrás de um proxy confiável.
fn from(endpoint: &Endpoint, address: &str) -> Endpoint {
    endpoint.with("x-forwarded-for", address)
}

const FIRST: &str = "45.80.10.20";
const SECOND: &str = "45.80.10.21";
const THIRD: &str = "2804:abc::1";

fn call(endpoint: &Endpoint, params: Value) -> JoinHandle<Reply> {
    send(endpoint.call("tools/call", params))
}

/// RF-17 e quarto critério de aceite, com um limite menor.
async fn address_has_its_own_limit(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_PER_IP", "2").start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let a = call(&from(&endpoint, FIRST), hold.params("a"));
    // O que o cliente escreve antes do endereço posto pelo proxy não conta.
    let spoofed = from(&endpoint, &format!("6.6.6.6, {FIRST}"));
    let b = call(&spoofed, hold.params("b"));
    hold.started("a").await;
    hold.started("b").await;
    let c = call(
        &from(&endpoint, &format!("7.7.7.7, {FIRST}")),
        hold.params("c"),
    );
    hold.assert_waiting("c").await;
    // Quem espera pelo próprio limite não atrasa os outros.
    let d = call(&from(&endpoint, SECOND), hold.params("d"));
    let e = call(&from(&endpoint, THIRD), hold.params("e"));
    hold.started("d").await;
    hold.started("e").await;
    assert!(!hold.has_started("c"));

    hold.finish("d", d).await;
    hold.assert_waiting("c").await;
    hold.finish("a", a).await;
    hold.started("c").await;
    for (id, task) in [("b", b), ("c", c), ("e", e)] {
        hold.finish(id, task).await;
    }
}

/// Outra sessão ou outro transporte não dá ao cliente mais tools.
async fn address_limit_covers_every_transport(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_PER_IP", "1").start().await;
    let (hold, endpoint) = (Hold::new(&server), from(&server.mcp(), FIRST));
    let (sse, _) = Sse::connect(&endpoint).await;
    let request = message(json!(1), "tools/call", hold.params("sse"));
    assert_eq!(sse.post(request).send().await.status, 202);
    hold.started("sse").await;
    let session = Session::open(&endpoint, "2025-11-25").await;
    let old = send(session.call("tools/call", hold.params("old")));
    hold.assert_waiting("old").await;
    let new = call(&endpoint, hold.params("new"));
    hold.assert_waiting("new").await;
    hold.release("sse");
    hold.started("old").await;
    hold.finish("old", old).await;
    hold.finish("new", new).await;
}

/// Os limites padrão: a 31ª espera, e a de outro IP executa.
async fn thirty_calls_of_one_address_run_by_default() {
    let server = Mode::Single.builder(tools::content()).start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let first = from(&endpoint, FIRST);
    let mut calls = Vec::new();
    for index in 1..=30 {
        let id = format!("n{index}");
        calls.push((id.clone(), call(&first, hold.params(&id))));
    }
    for (id, _) in &calls {
        hold.started(id).await;
    }
    let extra = call(&first, hold.params("extra"));
    hold.assert_waiting("extra").await;
    let other = call(&from(&endpoint, SECOND), hold.params("other"));
    hold.finish("other", other).await;
    assert!(!hold.has_started("extra"));
    let (id, task) = calls.pop().unwrap();
    hold.finish(&id, task).await;
    hold.finish("extra", extra).await;
    for (id, task) in calls {
        hold.finish(&id, task).await;
    }
}

/// 008 RF-15.
async fn headers_of_untrusted_peers_do_not_raise_the_limit() {
    let server = Mode::Single
        .builder(tools::content())
        .env("TRUSTED_PROXIES", "172.30.0.2/32")
        .env("WLM_TOOL_MAX_PER_IP", "1")
        .start()
        .await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let a = call(&from(&endpoint, FIRST), hold.params("a"));
    hold.started("a").await;
    let b = call(&from(&endpoint, SECOND), hold.params("b"));
    hold.assert_waiting("b").await;
    hold.finish("a", a).await;
    hold.finish("b", b).await;
}

async fn container_limit_covers_every_address(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "2").start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let a = call(&from(&endpoint, FIRST), hold.params("a"));
    let b = call(&from(&endpoint, SECOND), hold.params("b"));
    hold.started("a").await;
    hold.started("b").await;
    let c = call(&from(&endpoint, THIRD), hold.params("c"));
    hold.assert_waiting("c").await;
    hold.finish("b", b).await;
    hold.started("c").await;
    hold.finish("a", a).await;
    hold.finish("c", c).await;
}

/// Os limites são do container, não de cada servidor MCP.
async fn servers_share_the_container_limits() {
    let cases = [
        ("WLM_TOOL_MAX_TOTAL", SECOND),
        ("WLM_TOOL_MAX_PER_IP", FIRST),
    ];
    for (variable, address) in cases {
        let builder = Mode::Multi.builder(tools::content());
        let server = builder.env(variable, "1").start().await;
        let hold = Hold::new(&server);
        let other = server.content().path().join("other/tools");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("sh.json"), tools::shell().to_string()).unwrap();
        let other = from(&server.folder("other"), address);
        eventually("a pasta nova não apareceu", async || {
            let reply = other.call("tools/list", json!({})).send().await;
            (reply.status == 200 && reply.body.contains("script")).then_some(())
        })
        .await;

        let a = call(&from(&server.mcp(), FIRST), hold.params("a"));
        hold.started("a").await;
        let b = call(&other, script("echo b"));
        sleep(Duration::from_millis(300)).await;
        assert!(!b.is_finished(), "{variable}: não esperou");
        hold.finish("a", a).await;
        assert_eq!(output(&b.await.unwrap().result()), ("b\n", false));
    }
}

/// RF-15: um processo que saiu do grupo ocupa a vaga da tool até ser encerrado,
/// mesmo com outra em andamento. Só no Linux: nos demais sistemas, não há como
/// achá-lo.
async fn detached_processes_count_in_the_limits() {
    const CALLS: usize = 60;
    if !cfg!(target_os = "linux") {
        return;
    }
    let builder = Mode::Single.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "4").start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let long = call(&endpoint, hold.params("long"));
    hold.started("long").await;

    let mark = Mark::new();
    let text = format!("(setsid sleep {mark} > /dev/null 2>&1 &); echo ok");
    let calls: Vec<_> = (0..CALLS)
        .map(|index| {
            let address = format!("45.80.13.{}", index + 1);
            call(&from(&endpoint, &address), script(&text))
        })
        .collect();
    let mut most = 0;
    while calls.iter().any(|it| !it.is_finished()) {
        most = most.max(mark.processes().len());
        sleep(Duration::from_millis(5)).await;
    }
    most = most.max(mark.processes().len());
    for task in calls {
        assert_eq!(output(&task.await.unwrap().result()), ("ok\n", false));
    }
    // Três vagas, cada uma com o `sh`, o filho dele e o que se soltou.
    assert!(most <= 9, "{most}");
    mark.vanish(KILL_LIMIT).await;
    hold.finish("long", long).await;
}

/// RF-18.
async fn queue_follows_the_order_of_arrival(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "1").start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let first = call(&endpoint, hold.params("first"));
    hold.started("first").await;
    let mut calls = Vec::new();
    for index in 0..6 {
        // De endereços variados, para a ordem não depender deles.
        let endpoint = from(&endpoint, [FIRST, SECOND, THIRD][index % 3]);
        let text = format!("echo {index} >> .order");
        calls.push(call(&endpoint, script(&text)));
        sleep(Duration::from_millis(100)).await;
    }
    hold.finish("first", first).await;
    for task in calls {
        assert!(!output(&task.await.unwrap().result()).1);
    }
    let order = call(&endpoint, script("cat .order"))
        .await
        .unwrap()
        .result();
    assert_eq!(output(&order), ("0\n1\n2\n3\n4\n5\n", false));
}

/// RF-18: a espera dura até o tempo limite da tool.
async fn wait_ends_at_the_time_limit(mode: Mode) {
    let mut short = tools::shell();
    short["timeout"] = json!("400ms");
    let content = tools::content().file("tools/short.json", short.to_string());
    let builder = mode.builder(content);
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "1").start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let first = call(&endpoint, hold.params("first"));
    hold.started("first").await;
    let started = Instant::now();
    let mut params = script(": > .late");
    params["name"] = json!("short");
    let result = call(&endpoint, params).await.unwrap().result();
    let elapsed = started.elapsed();
    let (text, is_error) = output(&result);
    assert!(is_error && !text.is_empty(), "{text}");
    assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
    assert!(elapsed < KILL_LIMIT, "{elapsed:?}");
    hold.finish("first", first).await;
    // Quem desistiu não executa depois.
    call(&endpoint, script("echo ok")).await.unwrap().result();
    assert!(!server.content().has(".late"));
}

/// 004 RF-12 e RF-25, para quem ainda está na fila.
async fn cancelled_wait_leaves_the_queue(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "1").start().await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let first = call(&endpoint, hold.params("first"));
    hold.started("first").await;

    let new = call(&endpoint, hold.params("new"));
    hold.assert_waiting("new").await;
    let session = Session::open(&endpoint, "2025-11-25").await;
    let old = send(session.call("tools/call", hold.params("old")));
    hold.assert_waiting("old").await;
    let last = call(&endpoint, hold.params("last"));
    hold.assert_waiting("last").await;

    hang_up(new).await;
    let mut cancel = common::mcp::notification("notifications/cancelled");
    cancel["params"] = json!({"requestId": 7});
    session.post(cancel).send().await.assert_accepted();
    old.await.unwrap().assert_accepted();

    hold.finish("first", first).await;
    hold.finish("last", last).await;
    assert!(!hold.has_started("new") && !hold.has_started("old"));
}

/// Lugares da fila no container (006 RF-18).
const QUEUE: usize = 100;
/// Lugares que um cliente sozinho pode ocupar. Os demais são só para quem não
/// tem outra chamada em espera.
const QUEUE_SHARED: usize = 50;

/// A fila de um servidor, vista pelos clientes e pela métrica dela.
struct Queue {
    endpoint: Endpoint,
    metrics: Metrics,
}

impl Queue {
    /// O servidor precisa de `WLM_METRICS_LISTEN`.
    async fn new(server: &Server) -> Self {
        Self {
            endpoint: server.mcp(),
            metrics: Metrics::new(server).await,
        }
    }

    /// Chamadas em espera (010 RF-19).
    async fn len(&self) -> usize {
        let [queued] = self.metrics.read(["wlm_tools_queued"]).await;
        queued as usize
    }

    /// Envia ao mesmo tempo uma chamada de cada endereço. Exatamente `places`
    /// ficam na fila, e são devolvidas; as outras são recusadas sem esperar.
    async fn fill(&self, addresses: &[String], places: usize) -> Vec<JoinHandle<Reply>> {
        let expected = (addresses.len() - places, self.len().await + places);
        let started = Instant::now();
        let calls = addresses.iter();
        let calls = calls.map(|it| call(&from(&self.endpoint, it), script("echo ok")));
        let calls: Vec<_> = calls.collect();
        loop {
            let refused = calls.iter().filter(|it| it.is_finished()).count();
            let found = (refused, self.len().await);
            if found == expected {
                break;
            }
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "(recusadas, na fila): {found:?}, e não {expected:?}"
            );
            sleep(Duration::from_millis(20)).await;
        }
        let (refused, waiting): (Vec<_>, Vec<_>) =
            calls.into_iter().partition(JoinHandle::is_finished);
        for task in refused {
            assert_refused(&task.await.unwrap());
        }
        waiting
    }

    /// Não há lugar para uma chamada deste endereço. A espera seria de 30 s.
    async fn refuses(&self, address: &str) {
        let call = call(&from(&self.endpoint, address), script(": > .late"));
        let reply = timeout(Duration::from_secs(2), call).await;
        assert_refused(&reply.expect("a recusa não foi imediata").unwrap());
    }

    /// Espera a fila ficar com `len` chamadas, depois de alguém desistir.
    async fn shrinks_to(&self, len: usize) {
        eventually(&format!("a fila não voltou a {len}"), async || {
            (self.len().await == len).then_some(())
        })
        .await;
    }
}

fn assert_refused(reply: &Reply) {
    let result = reply.result();
    let (text, is_error) = output(&result);
    assert!(is_error && !text.is_empty(), "{result}");
}

/// RF-18: um cliente sozinho ocupa até 50 dos 100 lugares, e os outros 50 são de
/// quem não tem outra chamada em espera. Quem desiste devolve o lugar.
async fn full_queue_refuses_at_once() {
    const EXTRA: usize = 5;
    let mut short = tools::shell();
    short["timeout"] = json!("400ms");
    let content = tools::content().file("tools/short.json", short.to_string());
    let server = Mode::Single
        .builder(content)
        .env("WLM_TOOL_MAX_TOTAL", "1")
        .env("WLM_METRICS_LISTEN", "127.0.0.1:0")
        .start()
        .await;
    let (hold, endpoint) = (Hold::new(&server), server.mcp());
    let queue = Queue::new(&server).await;
    let first = call(&endpoint, hold.params("first"));
    hold.started("first").await;

    let same = vec![FIRST.to_owned(); QUEUE_SHARED + EXTRA];
    // Um lugar fica para THIRD.
    let others = 1..QUEUE - QUEUE_SHARED + EXTRA;
    let others: Vec<_> = others.map(|it| format!("45.80.11.{it}")).collect();
    let fill = async || {
        let mut calls = queue.fill(&same, QUEUE_SHARED).await;
        queue.refuses(FIRST).await;
        calls.extend(queue.fill(&[THIRD.to_owned()], 1).await);
        // Ainda há lugares, mas não para quem já espera, nem de outro endereço
        // do mesmo /64.
        queue.refuses(THIRD).await;
        queue.refuses("2804:abc::2").await;
        let places = QUEUE - QUEUE_SHARED - 1;
        calls.extend(queue.fill(&others, places).await);
        queue.refuses(SECOND).await;
        assert_eq!(queue.len().await, QUEUE);
        calls
    };

    let mut calls = fill().await;
    // Com um lugar devolvido, entra só um cliente que não esteja esperando.
    hang_up(calls.swap_remove(0)).await;
    queue.shrinks_to(QUEUE - 1).await;
    queue.refuses(FIRST).await;
    // A espera vencida também devolve o lugar.
    let mut params = script(": > .late");
    params["name"] = json!("short");
    let started = Instant::now();
    let reply = call(&from(&endpoint, SECOND), params).await.unwrap();
    assert_refused(&reply);
    let elapsed = started.elapsed();
    assert!(elapsed >= Duration::from_millis(400), "{elapsed:?}");
    queue.shrinks_to(QUEUE - 1).await;
    calls.extend(queue.fill(&[SECOND.to_owned()], 1).await);
    queue.refuses("45.80.12.1").await;

    for task in calls {
        hang_up(task).await;
    }
    queue.shrinks_to(0).await;
    let calls = fill().await;
    hold.finish("first", first).await;
    for task in calls {
        assert_eq!(output(&task.await.unwrap().result()), ("ok\n", false));
    }
    assert!(!server.content().has(".late"));
}

/// 007 RF-19.
async fn skill_tools_are_outside_the_limits(mode: Mode) {
    let skill = "---\nname: demo\ndescription: Example.\n---\nUse it.\n";
    let content = tools::content().file("skills/demo/SKILL.md", skill);
    let server = mode
        .builder(content)
        .env("WLM_TOOL_MAX_TOTAL", "1")
        .env("WLM_TOOL_MAX_PER_IP", "1")
        .start()
        .await;
    let hold = Hold::new(&server);
    let first = call(&server.mcp(), hold.params("first"));
    hold.started("first").await;
    for mut client in Client::every(&server.mcp()).await {
        let text = succeed(&mut client, "list_skills", json!({})).await;
        assert!(text.contains("demo"), "{text}");
        let text = succeed(&mut client, "read_skill", json!({"name": "demo"})).await;
        assert_eq!(text, skill);
    }
    assert!(!first.is_finished());
    hold.finish("first", first).await;
}

/// 004 RF-29: 1,5 MiB por conexão, com espaço para a maior resposta de cada tool.
async fn connection_has_space_for_eight_answers(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    let hold = Hold::new(&server);
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    let ids: Vec<_> = (0..9).map(|index| format!("n{index}")).collect();
    for id in &ids {
        let request = message(json!(id), "tools/call", hold.params(id));
        assert_eq!(sse.post(request).send().await.status, 202);
    }
    let started = || ids.iter().filter(|id| hold.has_started(id)).count();
    eventually("as oito não começaram", async || {
        (started() >= 8).then_some(())
    })
    .await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(started(), 8);
    // Só esta conexão espera.
    let (other, _) = Sse::connect(&server.mcp()).await;
    let request = message(json!(1), "tools/call", hold.params("other"));
    assert_eq!(other.post(request).send().await.status, 202);
    hold.started("other").await;

    for id in &ids {
        hold.release(id);
    }
    let mut found = Vec::new();
    for _ in &ids {
        let answer = sse.events.message().await;
        let id = answer["id"].as_str().unwrap().to_owned();
        assert_eq!(output(&answer["result"]).0, format!("{id}\n"));
        found.push(id);
    }
    found.sort();
    assert_eq!(found, ids);
}

/// Uma saída maior que o espaço da conexão não pode deixar a tool esperando para
/// sempre.
async fn large_output_limit_does_not_block_http_sse() {
    let builder = Mode::Single.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_OUTPUT", "8MiB").start().await;
    let (sse, _) = Sse::connect(&server.mcp()).await;
    let mut client = Client::Sse(Box::new(sse));
    for bytes in [10, 3 << 20, 10] {
        let script = format!("head -c {bytes} /dev/zero | tr '\\0' '#'");
        let text = succeed(&mut client, "sh", json!({"script": script})).await;
        assert_eq!(text.len(), bytes);
    }
}
