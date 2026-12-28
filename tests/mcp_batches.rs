//! Versão 2025-03-26: lotes JSON-RPC e requisições sem o cabeçalho de versão
//! (004 RF-13, RF-15 e RF-20). As listas, os prompts e os resources dela estão
//! em `mcp_content.rs`, com os das demais versões.

#[macro_use]
mod common;

use std::collections::BTreeSet;

use common::{
    Content, Mode, Server,
    mcp::{
        Endpoint, HEADER_MISMATCH, INVALID_REQUEST, MODERN, Session, UNSUPPORTED_VERSION,
        initialize_params, message, notification,
    },
};
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        batch_gets_one_answer_per_request,
        batch_accepts_fifty_messages,
        batch_of_notifications_has_no_answer,
        initialize_in_a_batch_is_refused,
        other_versions_refuse_batches,
        header_of_another_version_does_not_change_the_session,
        missing_version_header_uses_the_session,
        missing_version_header_and_session_is_2025_03_26,
    ]
}

const BATCHES: &str = "2025-03-26";

async fn start(mode: Mode) -> Server {
    let content = Content::new()
        .file("prompts/hello.md", "Hello.")
        .file("resources/note.txt", "A note.");
    mode.builder(content).start().await
}

fn ping(id: usize) -> Value {
    message(json!(id), "ping", json!({}))
}

fn pings(count: usize) -> Value {
    (0..count).map(ping).collect()
}

fn refuse_batch(reply: &common::mcp::Reply) {
    reply.assert_error(400, INVALID_REQUEST);
}

async fn batch_gets_one_answer_per_request(mode: Mode) {
    let server = start(mode).await;
    let session = Session::open(&server.mcp(), BATCHES).await;
    let batch = json!([
        message(json!("list"), "prompts/list", json!({})),
        notification("notifications/initialized"),
        message(json!(2), "prompts/get", json!({"name": "hello"})),
        message(
            json!(3),
            "resources/read",
            json!({"uri": "wlm://resources/note.txt"})
        ),
        message(json!(4), "unknown/method", json!({})),
        ping(5),
    ]);
    let reply = session.post(batch).send().await;
    assert_eq!(reply.status, 200, "{reply:#?}");

    // A norma do JSON-RPC permite as respostas em qualquer ordem.
    let messages = reply.messages();
    assert_eq!(messages.len(), 5, "{messages:#?}");
    let find = |id: Value| messages.iter().find(|message| message["id"] == id).unwrap();
    assert_eq!(find(json!("list"))["result"]["prompts"][0]["name"], "hello");
    let text = &find(json!(2))["result"]["messages"][0]["content"]["text"];
    assert_eq!(text.as_str().unwrap().trim_end(), "Hello.");
    assert_eq!(find(json!(3))["result"]["contents"][0]["text"], "A note.");
    assert_eq!(find(json!(4))["error"]["code"], -32601);
    assert_eq!(find(json!(5))["result"], json!({}));
}

async fn batch_accepts_fifty_messages(mode: Mode) {
    let server = start(mode).await;
    let session = Session::open(&server.mcp(), BATCHES).await;

    let reply = session.post(pings(50)).send().await;
    assert_eq!(reply.status, 200, "{reply:#?}");
    let ids: BTreeSet<_> = reply.messages().iter().map(|m| m["id"].as_u64()).collect();
    assert_eq!(ids, (0..50).map(Some).collect());

    refuse_batch(&session.post(pings(51)).send().await);
    // O limite conta mensagens, não só requisições.
    let mut batch = pings(50);
    let extra = notification("notifications/initialized");
    batch.as_array_mut().unwrap().push(extra);
    refuse_batch(&session.post(batch).send().await);
    // JSON-RPC 2.0: um lote vazio é uma requisição inválida.
    refuse_batch(&session.post(json!([])).send().await);
}

async fn batch_of_notifications_has_no_answer(mode: Mode) {
    let server = start(mode).await;
    let session = Session::open(&server.mcp(), BATCHES).await;
    let notice = notification("notifications/initialized");
    let reply = session.post(json!([notice, notice])).send().await;
    reply.assert_accepted();
}

async fn initialize_in_a_batch_is_refused(mode: Mode) {
    let server = start(mode).await;
    let endpoint = server.mcp();
    let session = Session::open(&endpoint, BATCHES).await;
    let initialize = message(json!(1), "initialize", initialize_params(BATCHES));
    for batch in [json!([initialize]), json!([ping(2), initialize])] {
        for request in [endpoint.post(batch.clone()), session.post(batch)] {
            let reply = request.send().await;
            assert_eq!(reply.header("mcp-session-id"), None, "{reply:#?}");
            let messages = reply.messages();
            let refused = |m: &Value| m["error"]["code"] == INVALID_REQUEST;
            assert!(messages.iter().any(refused), "{messages:#?}");
            let started = |m: &Value| m["result"].get("protocolVersion").is_some();
            assert!(!messages.iter().any(started), "{messages:#?}");
        }
    }
    // Os outros itens são atendidos.
    let reply = session.post(json!([ping(2), initialize, ping(3)]));
    let reply = reply.send().await;
    assert_eq!(reply.status, 200, "{reply:#?}");
    let messages = reply.messages();
    assert_eq!(messages.len(), 3, "{messages:#?}");
    for (index, id) in [(0, 2), (2, 3)] {
        assert_eq!(messages[index]["id"], id);
        assert_eq!(messages[index]["result"], json!({}));
    }
    assert_eq!(messages[1]["id"], 1);
    assert_eq!(messages[1]["error"]["code"], INVALID_REQUEST);
}

async fn other_versions_refuse_batches(mode: Mode) {
    let server = start(mode).await;
    let endpoint = server.mcp();
    for version in ["2025-06-18", "2025-11-25"] {
        let session = Session::open(&endpoint, version).await;
        refuse_batch(&session.post(pings(2)).send().await);
        // Sem o cabeçalho, vale a versão negociada, não 2025-03-26.
        let request = session.post(pings(2)).without("mcp-protocol-version");
        refuse_batch(&request.send().await);
    }

    let request = endpoint.call("prompts/list", json!({})).body(pings(2));
    let reply = request.send().await;
    assert_eq!(reply.status, 400, "{MODERN}: {reply:#?}");
}

/// RF-13: na sessão, vale a versão negociada, seja qual for o cabeçalho.
async fn header_of_another_version_does_not_change_the_session(mode: Mode) {
    let server = start(mode).await;
    let endpoint = server.mcp();
    for negotiated in common::mcp::LEGACY {
        let session = Session::open(&endpoint, negotiated).await;
        let batches = negotiated == BATCHES;
        for declared in ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"] {
            let case = format!("{declared} em {negotiated}");
            let with = |request: common::mcp::Request| {
                request.header("mcp-protocol-version", declared).send()
            };
            // Uma mensagem comum não é recusada pela divergência.
            let reply = with(session.call("prompts/list", json!({}))).await;
            assert_eq!(reply.result()["prompts"][0]["name"], "hello", "{case}");
            let notice = notification("notifications/initialized");
            with(session.post(notice)).await.assert_accepted();

            let reply = with(session.post(pings(2))).await;
            if batches {
                assert_eq!(reply.messages().len(), 2, "{case}");
            } else {
                refuse_batch(&reply);
            }
        }
    }
}

async fn missing_version_header_uses_the_session(mode: Mode) {
    let server = start(mode).await;
    let endpoint = server.mcp();
    for version in common::mcp::LEGACY {
        let session = Session::open(&endpoint, version).await;
        let request = session.call("prompts/list", json!({}));
        let reply = request.without("mcp-protocol-version").send().await;
        assert_eq!(reply.result()["prompts"][0]["name"], "hello", "{version}");
    }
    let session = Session::open(&endpoint, BATCHES).await;
    let request = session.post(pings(2)).without("mcp-protocol-version");
    assert_eq!(request.send().await.messages().len(), 2);
}

/// A versão assumida usa sessão, e por isso a falta dela é o erro (RF-15). Um
/// erro da versão nova faria o cliente concluir que o servidor só fala ela.
async fn missing_version_header_and_session_is_2025_03_26(mode: Mode) {
    let server = start(mode).await;
    let endpoint: Endpoint = server.mcp();
    let one = message(json!(1), "prompts/list", json!({}));
    for body in [one, pings(2)] {
        let reply = endpoint.post(body).send().await;
        assert_eq!(reply.status, 400, "{reply:#?}");
        for code in [HEADER_MISMATCH, UNSUPPORTED_VERSION] {
            assert!(!reply.body.contains(&code.to_string()), "{reply:#?}");
        }
    }
}
