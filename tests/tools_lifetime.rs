//! Fim das tools: tempo limite, cancelamento e encerramento do servidor (006
//! RF-15; 004 RF-12, RF-16, RF-24 e RF-25; 001, encerramento).

#[macro_use]
mod common;

use std::time::Duration;

use common::{
    Content, Mode, Server,
    mcp::{Client, Session, Sse, message, notification},
    tools::{self, Hold, KILL_LIMIT, Mark, fail, hang_up, no_children, output, script, send},
};
use reqwest::StatusCode;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

mcp_tests! {
    both_modes: [
        time_limit_ends_the_whole_group,
        polite_processes_can_clean_up,
        child_that_keeps_the_output_open_does_not_hold_the_call,
        background_child_does_not_outlive_the_time_limit,
        closing_the_connection_cancels_the_newest_version,
        cancelled_tool_that_ignores_the_signal_is_killed,
        notification_cancels_a_call_of_the_session,
        closing_the_connection_does_not_cancel_a_session_call,
        ending_the_session_cancels_its_calls,
        notification_cancels_a_call_over_http_sse,
        closing_http_sse_cancels_its_calls,
    ]
    once: [
        nearest_time_limit_prevails,
        ended_orphans_do_not_wait_for_the_sweep,
        stop_waits_for_a_tool_that_finishes,
        stop_kills_what_remains,
        stop_kills_tools_without_a_connection,
        stop_kills_tools_already_cancelled,
    ]
}

/// Ignora `SIGTERM`, assim como os filhos. `sleep` em primeiro plano mantém o
/// `sh` vivo.
fn stubborn(mark: &Mark) -> String {
    format!("trap '' TERM; sleep {mark} & sleep {mark}; : # {mark}")
}

fn cancelled(id: i64) -> Value {
    let mut message = notification("notifications/cancelled");
    message["params"] = json!({"requestId": id, "reason": "test"});
    message
}

/// Só faz sentido com o servidor livre: uma tool rápida ainda roda.
async fn assert_free(server: &Server) {
    let reply = server.mcp().call("tools/call", script("echo ok"));
    assert_eq!(output(&reply.send().await.result()), ("ok\n", false));
    no_children(server).await;
}

// --- Tempo limite ------------------------------------------------------------

/// RF-15 e segundo critério de aceite, em todas as versões.
async fn time_limit_ends_the_whole_group(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_TIMEOUT", "500ms").start().await;
    let calls = Client::every(&server.mcp())
        .await
        .into_iter()
        .map(|client| {
            // Com um filho comum e um neto, e teimosos ou não.
            tokio::spawn(async move {
                let mut client = client;
                let mark = Mark::new();
                let tree = format!("sleep {mark} & (sleep {mark} & wait) & wait # {mark}");
                for text in [tree, stubborn(&mark)] {
                    let started = Instant::now();
                    let text = fail(&mut client, "sh", json!({"script": text})).await;
                    let elapsed = started.elapsed();
                    assert!(elapsed >= Duration::from_millis(500), "{elapsed:?}");
                    assert!(elapsed < KILL_LIMIT, "{elapsed:?}");
                    assert!(text.contains("timed out"), "{text}");
                    mark.vanish(KILL_LIMIT).await;
                }
            })
        });
    for call in calls.collect::<Vec<_>>() {
        call.await.unwrap();
    }
    assert_free(&server).await;
}

/// Tempos limite em segundos, para os testes em que a tool precisa fazer algo
/// antes de ele vencer. Em uma máquina ocupada, o primeiro pode não bastar; a
/// tentativa então não prova nada, e a seguinte dá mais tempo.
const TRIES: [u64; 3] = [1, 3, 9];

/// A tool `sh`, também com o nome `sh-<segundos>` e cada um dos [`TRIES`].
fn content_with_limits() -> Content {
    TRIES.iter().fold(tools::content(), |content, seconds| {
        let mut tool = tools::shell();
        tool["timeout"] = json!(format!("{seconds}s"));
        content.file(&format!("tools/sh-{seconds}.json"), tool.to_string())
    })
}

/// Roda `text` com cada tempo limite, até que `is_ready` aceite a saída.
async fn call_until_ready(
    server: &Server,
    text: &str,
    is_ready: impl Fn(&str, bool) -> bool,
) -> (String, bool) {
    for seconds in TRIES {
        let mut params = script(text);
        params["name"] = json!(format!("sh-{seconds}"));
        let started = Instant::now();
        let result = server
            .mcp()
            .call("tools/call", params)
            .send()
            .await
            .result();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(seconds) + KILL_LIMIT,
            "{elapsed:?}"
        );
        let (text, is_error) = output(&result);
        if is_ready(text, is_error) {
            return (text.to_owned(), is_error);
        }
        assert!(text.contains("timed out"), "{text}");
    }
    panic!("a tool não ficou pronta em nenhuma tentativa");
}

/// RF-15: `SIGTERM` vem antes, com tempo para reagir.
async fn polite_processes_can_clean_up(mode: Mode) {
    let server = mode.builder(content_with_limits()).start().await;
    let mark = Mark::new();
    let text =
        format!("trap 'sleep 0.3; : > .cleaned; exit 0' TERM; echo ready; sleep {mark} & wait");
    let (text, is_error) = call_until_ready(&server, &text, |text, _| text.contains("ready")).await;
    assert!(is_error && text.contains("timed out"), "{text}");
    mark.vanish(KILL_LIMIT).await;
    common::eventually("sem tempo para reagir", async || {
        server.content().has(".cleaned").then_some(())
    })
    .await;
}

/// A spec não diz se a chamada termina com o pai ou no tempo limite; nos dois
/// casos ela termina, e nada fica para trás.
async fn child_that_keeps_the_output_open_does_not_hold_the_call(mode: Mode) {
    let server = mode.builder(content_with_limits()).start().await;
    let mark = Mark::new();
    for child in [
        format!("sleep {mark} &"),
        format!("(trap '' TERM; sleep {mark}) &"),
    ] {
        let text = format!("{child} echo done");
        call_until_ready(&server, &text, |text, _| text.contains("done")).await;
        mark.vanish(Duration::from_secs(1) + KILL_LIMIT).await;
    }
    assert_free(&server).await;
}

async fn background_child_does_not_outlive_the_time_limit(mode: Mode) {
    let server = mode.builder(content_with_limits()).start().await;
    let mark = Mark::new();
    let text = format!("sleep {mark} > /dev/null 2>&1 & echo done");
    let ended = call_until_ready(&server, &text, |_, is_error| !is_error).await;
    assert_eq!(ended, ("done\n".to_owned(), false));
    mark.vanish(Duration::from_secs(1) + KILL_LIMIT).await;
    assert_free(&server).await;
}

/// RF-15: tool, servidor e variável, nesta ordem.
async fn nearest_time_limit_prevails() {
    for (variable, server_limit, tool_limit, expires) in [
        ("200ms", None, None, true),
        ("60s", Some("200ms"), None, true),
        ("60s", Some("60s"), Some("200ms"), true),
        ("200ms", Some("60s"), None, false),
        ("200ms", Some("200ms"), Some("60s"), false),
    ] {
        let mut tool = tools::shell();
        if let Some(limit) = tool_limit {
            tool["timeout"] = json!(limit);
        }
        let mut content = tools::content().file("tools/sh.json", tool.to_string());
        if let Some(limit) = server_limit {
            let limits = format!("limits:\n  toolTimeout: {limit}\n");
            content = content.file("server.yaml", limits);
        }
        let builder = Mode::Single.builder(content);
        let server = builder.env("WLM_TOOL_TIMEOUT", variable).start().await;
        let request = server
            .mcp()
            .call("tools/call", script("sleep 1; echo done"));
        let result = request.send().await.result();
        let (text, is_error) = output(&result);
        let case = format!("{variable}, {server_limit:?}, {tool_limit:?}");
        assert_eq!(is_error, expires, "{case}: {text}");
        assert_eq!(text == "done\n", !expires, "{case}: {text}");
    }
}

/// RF-15: até serem recolhidos, os processos terminados contam no limite do
/// container, e bastam algumas centenas para nenhuma tool começar. Só no Linux:
/// nos demais sistemas, os órfãos não vão para o servidor.
async fn ended_orphans_do_not_wait_for_the_sweep() {
    if !cfg!(target_os = "linux") {
        return;
    }
    // A primeira varredura ocorre 1 s depois da primeira tool.
    const LIMIT: Duration = Duration::from_millis(700);
    let orphan = "(sh -c 'echo $$ > .partial; mv .partial .orphan' &)";
    for (case, text) in [
        (
            "deixado por uma tool que terminou",
            "sleep 60 > /dev/null 2>&1 & echo $! > .partial; mv .partial .orphan".to_owned(),
        ),
        (
            "durante a tool",
            format!("{orphan} > /dev/null 2>&1; sleep 60"),
        ),
        // Um filho segura a saída, e o líder, já terminado, espera por ela.
        (
            "com o líder terminado",
            format!("sleep 60 & sleep 0.1; {orphan} > /dev/null 2>&1"),
        ),
    ] {
        // Uma máquina ocupada pode atrasar algumas tentativas, e a varredura não
        // salva nenhuma: o servidor é sempre novo.
        let mut times = Vec::new();
        while times.last().is_none_or(|time| *time >= LIMIT) {
            assert!(times.len() < 5, "{case}: {times:?}");
            let server = Mode::Single.builder(tools::content()).start().await;
            let started = Instant::now();
            let call = send(server.mcp().call("tools/call", script(&text)));
            let file = server.content().path().join(".orphan");
            let pid = loop {
                if let Ok(text) = std::fs::read_to_string(&file) {
                    break common::Pid::from_raw(text.trim().parse().unwrap()).unwrap();
                }
                assert!(started.elapsed() < common::LIMIT, "{case}");
                sleep(Duration::from_millis(5)).await;
            };
            while common::process_exists(pid) {
                assert!(started.elapsed() < common::LIMIT, "{case}");
                sleep(Duration::from_millis(5)).await;
            }
            times.push(started.elapsed());
            call.abort();
        }
    }
}

// --- Cancelamento ------------------------------------------------------------

/// 004 RF-12.
async fn closing_the_connection_cancels_the_newest_version(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "1").start().await;
    let mark = Mark::new();
    let text = format!("sleep {mark} & sleep {mark}; : # {mark}");
    let call = send(server.mcp().call("tools/call", script(&text)));
    mark.appear(3).await;
    hang_up(call).await;
    mark.vanish(KILL_LIMIT).await;
    // A vaga foi devolvida.
    assert_free(&server).await;
}

async fn cancelled_tool_that_ignores_the_signal_is_killed(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_TOTAL", "1").start().await;
    let mark = Mark::new();
    let call = send(server.mcp().call("tools/call", script(&stubborn(&mark))));
    mark.appear(3).await;
    hang_up(call).await;
    mark.vanish(KILL_LIMIT).await;
    assert_free(&server).await;
}

/// 004 RF-25. As chamadas de [`Session::call`] têm o identificador 7.
async fn notification_cancels_a_call_of_the_session(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    for version in common::mcp::LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        let other = Session::open(&server.mcp(), version).await;
        let (mark, kept) = (Mark::new(), Mark::new());
        let call = send(session.call("tools/call", script(&format!("sleep {mark}"))));
        let kept_call = send(other.call("tools/call", script(&format!("sleep {kept}"))));
        mark.appear(1).await;
        kept.appear(1).await;

        // Outra chamada não é afetada.
        session.post(cancelled(8)).send().await.assert_accepted();
        assert!(session.is_alive().await);
        assert!(!mark.processes().is_empty());

        session.post(cancelled(7)).send().await.assert_accepted();
        call.await.unwrap().assert_accepted();
        mark.vanish(KILL_LIMIT).await;
        assert!(session.is_alive().await);
        // Nem a de mesmo identificador em outra sessão.
        assert!(!kept_call.is_finished());
        assert!(!kept.processes().is_empty());
        other.delete().send().await;
        kept.vanish(KILL_LIMIT).await;
    }
    assert_free(&server).await;
}

/// 004 RF-25: a tool segue até terminar.
async fn closing_the_connection_does_not_cancel_a_session_call(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    for version in common::mcp::LEGACY {
        let hold = Hold::new(&server);
        let session = Session::open(&server.mcp(), version).await;
        let params = hold.params_with(version, &format!(": > .finished.{version}"));
        let call = send(session.call("tools/call", params));
        hold.started(version).await;
        hang_up(call).await;
        sleep(Duration::from_millis(300)).await;
        hold.release(version);
        common::eventually("a tool foi cancelada", async || {
            let name = format!(".finished.{version}");
            server.content().has(&name).then_some(())
        })
        .await;
        assert!(session.is_alive().await);
    }
    assert_free(&server).await;
}

/// 004 RF-16.
async fn ending_the_session_cancels_its_calls(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    for version in common::mcp::LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        let mark = Mark::new();
        let call = send(session.call("tools/call", script(&format!("sleep {mark}"))));
        mark.appear(1).await;
        let reply = session.delete().send().await;
        assert_eq!(reply.status, StatusCode::NO_CONTENT);
        mark.vanish(KILL_LIMIT).await;
        // A conexão da chamada também termina.
        call.await.unwrap();
    }
    assert_free(&server).await;
}

/// 004 RF-25.
async fn notification_cancels_a_call_over_http_sse(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    let mark = Mark::new();
    let params = script(&format!("sleep {mark}"));
    let request = message(json!(500), "tools/call", params);
    assert_eq!(sse.post(request).send().await.status, 202);
    mark.appear(1).await;
    // Uma tool em execução não para a conexão.
    assert_eq!(sse.request("ping", json!({})).await, Ok(json!({})));
    assert_eq!(sse.post(cancelled(500)).send().await.status, 202);
    mark.vanish(KILL_LIMIT).await;
    // Nenhuma resposta da chamada cancelada chega antes desta.
    assert_eq!(sse.request("ping", json!({})).await, Ok(json!({})));
    assert_free(&server).await;
}

/// 004 RF-24.
async fn closing_http_sse_cancels_its_calls(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    let (sse, _) = Sse::connect(&server.mcp()).await;
    let (other, _) = Sse::connect(&server.mcp()).await;
    let (mark, kept) = (Mark::new(), Mark::new());
    for (connection, mark) in [(&sse, &mark), (&sse, &mark), (&other, &kept)] {
        let request = message(json!(1), "tools/call", script(&format!("sleep {mark}")));
        assert_eq!(connection.post(request).send().await.status, 202);
    }
    mark.appear(2).await;
    kept.appear(1).await;
    drop(sse);
    mark.vanish(KILL_LIMIT).await;
    assert!(!kept.processes().is_empty());
    drop(other);
    kept.vanish(KILL_LIMIT).await;
    assert_free(&server).await;
}

// --- Encerramento ------------------------------------------------------------

/// O prazo total de 001, com folga para uma máquina ocupada.
const STOP_LIMIT: Duration = Duration::from_secs(14);

async fn stop_waits_for_a_tool_that_finishes() {
    let server = Mode::Single.builder(tools::content()).start().await;
    let hold = Hold::new(&server);
    let modern = send(server.mcp().call("tools/call", hold.params("modern")));
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    let legacy = send(session.call("tools/call", hold.params("legacy")));
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    let request = message(json!("sse"), "tools/call", hold.params("sse"));
    assert_eq!(sse.post(request).send().await.status, 202);
    for id in ["modern", "legacy", "sse"] {
        hold.started(id).await;
    }
    let started = Instant::now();
    server.signal(common::Signal::TERM);
    server.wait_event("stopping").await;
    sleep(Duration::from_millis(200)).await;
    hold.finish("modern", modern).await;
    hold.finish("legacy", legacy).await;
    hold.release("sse");
    let answer = sse.events.message().await;
    assert_eq!(answer["id"], "sse", "{answer}");
    assert_eq!(output(&answer["result"]), ("sse\n", false));
    drop(hold);
    let exit = server.wait_exit().await;
    assert!(started.elapsed() < Duration::from_secs(5), "{exit:#?}");
    assert_eq!(exit.status.code(), Some(0), "{exit:#?}");
}

/// Confere que o servidor sai no prazo e que nada sobrevive a ele.
async fn stop(server: Server, mark: &Mark) {
    let started = Instant::now();
    let exit = server.stop().await;
    assert!(started.elapsed() < STOP_LIMIT, "{:?}", started.elapsed());
    assert_eq!(exit.status.code(), Some(0), "{exit:#?}");
    mark.vanish(Duration::from_millis(500)).await;
}

async fn stop_kills_what_remains() {
    let server = Mode::Single.builder(tools::content()).start().await;
    let mark = Mark::new();
    let text = script(&stubborn(&mark));
    let modern = send(server.mcp().call("tools/call", text.clone()));
    let (sse, _) = Sse::connect(&server.mcp()).await;
    let request = message(json!(1), "tools/call", text);
    assert_eq!(sse.post(request).send().await.status, 202);
    mark.appear(6).await;
    stop(server, &mark).await;
    // Com erro de conexão ou com uma resposta, a chamada termina.
    modern.abort();
}

/// A chamada de uma sessão continua depois da queda da conexão, e não há
/// requisição em andamento que atrase a saída.
async fn stop_kills_tools_without_a_connection() {
    let server = Mode::Single.builder(tools::content()).start().await;
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    let mark = Mark::new();
    let call = send(session.call("tools/call", script(&stubborn(&mark))));
    mark.appear(3).await;
    hang_up(call).await;
    stop(server, &mark).await;
}

/// O sinal chega entre o `SIGTERM` e o `SIGKILL` de um cancelamento.
async fn stop_kills_tools_already_cancelled() {
    let server = Mode::Single.builder(tools::content()).start().await;
    let mark = Mark::new();
    let call = send(server.mcp().call("tools/call", script(&stubborn(&mark))));
    mark.appear(3).await;
    hang_up(call).await;
    sleep(Duration::from_millis(300)).await;
    stop(server, &mark).await;
}
