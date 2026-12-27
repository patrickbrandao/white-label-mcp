//! O que a execução de tools muda no resto do servidor: logs, tools automáticas
//! de skills, atualização e ociosidade (010 RF-14 e RF-15; 007 RF-18; 005 RF-08,
//! RF-11 e RF-13).

#[macro_use]
mod common;

use std::time::Duration;

use common::{
    Mode, Server, eventually,
    mcp::{Client, INVALID_PARAMS, Session, Sse, values},
    tools::{self, Hold, output, refuse, send, succeed},
};
use serde_json::{Value, json};
use tokio::time::sleep;

mcp_tests! {
    ignore = "aguarda a tarefa 025";
    both_modes: [
        logs_have_no_trace_of_a_call,
        user_tool_replaces_the_automatic_one,
        changes_to_tools_take_effect,
        change_does_not_affect_a_running_tool,
        running_tool_keeps_the_cache,
    ]
}

/// 010, terceiro critério de aceite. O nível dos testes já é `debug`.
async fn logs_have_no_trace_of_a_call(mode: Mode) {
    const SECRETS: [&str; 9] = [
        "token-7f3a",
        "value-7f3a",
        "item-7f3a",
        "refused-7f3a",
        "unknown-7f3a",
        "stdout-7f3a",
        "stderr-7f3a",
        "late-7f3a",
        "variable-7f3a",
    ];
    let show = json!({
        "command": ["sh", "-c", "printf 'std%s-7f3a' out; printf 'std%s-7f3a' err >&2; exit $1",
            "sh", "{{code}}", "{{text}}", "{{list}}"],
        "params": {
            "code": {"type": "integer", "required": true},
            "text": {"type": "string", "pattern": "^value"},
            "list": {"type": "array", "items": "string"},
        },
    });
    let late = json!({
        "command": ["sh", "-c", "printf 'la%s-7f3a' te; sleep 60", "sh", "{{text}}"],
        "params": {"text": {"type": "string"}},
        "timeout": "200ms",
        "env": "all",
    });
    let content = tools::content()
        .file("tools/show.json", show.to_string())
        .file("tools/late.json", late.to_string())
        .file("tools/missing.json", "{\"command\": [\"./missing\"]}")
        .file("server.yaml", "token:\n  env: TOKEN_ACME\n");
    let builder = mode.builder(content).env("TOKEN_ACME", SECRETS[0]);
    let server = builder.env("VISIBLE", SECRETS[8]).start().await;
    let mut calls = 0;
    for mut client in Client::every(&server.mcp().token(SECRETS[0])).await {
        for (name, arguments, expected) in [
            (
                "show",
                json!({"code": 0, "text": "value-7f3a", "list": ["item-7f3a"]}),
                Some("stdout-7f3a"),
            ),
            (
                "show",
                json!({"code": 3, "text": "value-7f3a"}),
                Some("stderr-7f3a"),
            ),
            ("show", json!({"code": 0, "text": "refused-7f3a"}), None),
            ("show", json!({"code": "refused-7f3a"}), None),
            ("show", json!({"code": 0, "unknown-7f3a": 1}), None),
            ("late", json!({"text": "value-7f3a"}), None),
        ] {
            let result = client.call_tool(name, arguments).await.unwrap();
            let text = output(&result).0;
            // Sem isto, o teste poderia procurar o que nunca existiu.
            assert!(expected.is_none_or(|it| text.contains(it)), "{text}");
            calls += 1;
        }
        refuse(&mut client, "missing", json!({})).await;
        calls += 1;
        let malformed = client.call_tool("show", json!(["value-7f3a"])).await;
        assert_eq!(malformed.unwrap_err()["code"], INVALID_PARAMS);
    }
    let exit = server.stop().await;
    for text in exit.logs.iter().map(Value::to_string).chain([exit.stderr]) {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} no log: {text}");
        }
    }
    // As chamadas foram registradas, com o nome da tool.
    let requests = exit.logs.iter().filter(|event| {
        let is_call = event["event"] == "request" && event["method"] == "tools/call";
        is_call && ["show", "late", "missing"].contains(&event["item"].as_str().unwrap_or(""))
    });
    assert!(requests.count() >= calls, "{:#?}", exit.logs);
}

/// 007 RF-18.
async fn user_tool_replaces_the_automatic_one(mode: Mode) {
    let content = tools::content()
        .file(
            "skills/demo/SKILL.md",
            "---\nname: demo\ndescription: Example.\n---\nUse it.\n",
        )
        .file(
            "tools/read_skill.yaml",
            "description: Mine\ncommand: [echo, mine]\n",
        );
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let list = client.list("tools").await;
        assert_eq!(values(&list, "name"), ["list_skills", "read_skill", "sh"]);
        assert_eq!(list[1]["description"], "Mine");
        let text = succeed(&mut client, "read_skill", json!({})).await;
        assert_eq!(text, "mine\n");
        let text = succeed(&mut client, "list_skills", json!({})).await;
        assert!(text.contains("demo"), "{text}");
    }
    let warns =
        |event: &Value| event["level"] == "warn" && event.to_string().contains("read_skill");
    server.wait_log("aviso de tool substituída", warns).await;
}

fn echo(description: &str, text: &str) -> String {
    json!({"description": description, "command": ["echo", text]}).to_string()
}

/// 005 RF-08 e RF-11, vistos por quem chama a tool.
async fn changes_to_tools_take_effect(mode: Mode) {
    const NOTICE: &str = "notifications/tools/list_changed";
    let content = tools::content().file("tools/a.json", echo("A", "one"));
    let server = mode.fast(content).start().await;
    let endpoint = server.mcp();
    let mut client = Client::Modern(endpoint.clone());
    assert_eq!(succeed(&mut client, "a", json!({})).await, "one\n");
    let filter = json!({"toolsListChanged": true});
    let (mut new, _) = endpoint.listen(json!(1), filter).await;
    let session = Session::open(&endpoint, "2025-11-25").await;
    let mut old = session.get().events().await;
    let (mut sse, _) = Sse::connect(&endpoint).await;

    let content = server.content();
    let mut notices = async || {
        new.notice(NOTICE).await;
        old.notice(NOTICE).await;
        sse.notice(NOTICE).await;
    };
    // Nova.
    content.write("tools/b.json", echo("B", "two"));
    notices().await;
    assert_eq!(succeed(&mut client, "b", json!({})).await, "two\n");
    // Alterada, no que a lista mostra e no comando.
    content.write("tools/a.json", echo("Changed", "three"));
    notices().await;
    assert_eq!(succeed(&mut client, "a", json!({})).await, "three\n");
    // Alterada só no comando, que a lista não mostra.
    content.write("tools/a.json", echo("Changed", "four"));
    eventually("o comando novo não valeu", async || {
        let text = succeed(&mut client, "a", json!({})).await;
        (text == "four\n").then_some(())
    })
    .await;
    // Removida.
    content.remove("tools/b.json");
    notices().await;
    let error = client.call_tool("b", json!({})).await.unwrap_err();
    assert_eq!(error["code"], INVALID_PARAMS);
}

async fn change_does_not_affect_a_running_tool(mode: Mode) {
    let server = mode.fast(tools::content()).start().await;
    let hold = Hold::new(&server);
    let call = send(server.mcp().call("tools/call", hold.params("a")));
    hold.started("a").await;
    server.content().remove("tools/sh.json");
    eventually("a tool não sumiu", async || {
        server.mcp().list("tools").await.is_empty().then_some(())
    })
    .await;
    hold.finish("a", call).await;
}

async fn note(server: &Server) -> String {
    let mut client = Client::Modern(server.mcp());
    client.text("wlm://resources/note.txt").await.unwrap()
}

/// 005 RF-12 e RF-13. Sem checagem de mudanças, só a liberação do cache faz o
/// arquivo ser lido de novo.
async fn running_tool_keeps_the_cache(mode: Mode) {
    let content = tools::content().file("resources/note.txt", "one");
    let builder = mode.builder(content).env("WLM_REFRESH_MODE", "off");
    let server = builder.env("WLM_IDLE_TIMEOUT", "400ms").start().await;
    let hold = Hold::new(&server);
    let call = send(server.mcp().call("tools/call", hold.params("a")));
    hold.started("a").await;
    assert_eq!(note(&server).await, "one");
    server.content().write("resources/note.txt", "two");
    sleep(Duration::from_millis(1500)).await;
    assert_eq!(note(&server).await, "one");

    hold.finish("a", call).await;
    // A contagem recomeça a cada leitura; ver `mcp_refresh`.
    let mut wait = Duration::from_millis(800);
    loop {
        sleep(wait).await;
        if note(&server).await == "two" {
            break;
        }
        wait *= 2;
        assert!(wait < common::LIMIT, "o cache não foi liberado");
    }
}
