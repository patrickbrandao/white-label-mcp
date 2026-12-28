//! Transporte HTTP+SSE da versão 2024-11-05 (004 RF-21 a RF-25).

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::{
    Content, Mode, Server, eventually,
    mcp::{HTTP_SSE, METHOD_NOT_FOUND, Sse, initialize_params, message, notification},
};
use reqwest::Method;
use serde_json::json;

mcp_tests! {
    both_modes: [
        connection_goes_through_the_whole_cycle,
        endpoint_is_relative_and_random,
        answers_go_only_to_their_connection,
        closing_the_connection_ends_the_session,
        unknown_session_is_refused,
        change_notices_reach_the_connection,
        change_right_after_the_connection_is_not_lost,
        newer_versions_are_negotiated,
        accept_is_not_checked_in_messages,
        connections_do_not_delay_the_exit,
    ]
}

async fn start(mode: Mode) -> Server {
    let content = Content::new()
        .file("INSTRUCTIONS.md", "Use the prompts.")
        .file("server.yaml", "title: Demo")
        .file("prompts/hello.md", "Hello.");
    mode.fast(content).start().await
}

async fn connection_goes_through_the_whole_cycle(mode: Mode) {
    let server = start(mode).await;
    let (mut sse, info) = Sse::connect(&server.mcp()).await;
    let instructions = info["instructions"].as_str().unwrap();
    assert_eq!(instructions.trim_end(), "Use the prompts.");
    assert_eq!(info["protocolVersion"], HTTP_SSE);
    assert_eq!(info["capabilities"]["prompts"]["listChanged"], true);
    assert_ne!(info["capabilities"]["resources"]["subscribe"], true);

    assert_eq!(sse.request("ping", json!({})).await, Ok(json!({})));
    let params = json!({"name": "hello"});
    let prompt = sse.request("prompts/get", params).await.unwrap();
    let text = &prompt["messages"][0]["content"]["text"];
    assert_eq!(text.as_str().unwrap().trim_end(), "Hello.");
    let error = sse.request("unknown/method", json!({})).await.unwrap_err();
    assert_eq!(error["code"], METHOD_NOT_FOUND);

    // RF-22: a resposta não vai no POST.
    let request = sse.post(message(json!("last"), "ping", json!({})));
    let reply = request.send().await;
    assert_eq!(reply.status, 202);
    assert!(!reply.body.contains("jsonrpc"), "{reply:#?}");
    assert_eq!(sse.events.message().await["id"], "last");
}

/// RF-21 e RF-23.
async fn endpoint_is_relative_and_random(mode: Mode) {
    let server = start(mode).await;
    // Atrás de um proxy, o servidor não sabe a própria origem.
    let endpoint = server.mcp().with("x-forwarded-host", "example.com");
    let (first, second) = (Sse::open(&endpoint).await, Sse::open(&endpoint).await);
    let path = match mode {
        Mode::Single => "/messages?".to_owned(),
        Mode::Multi => format!("/{}/messages?", common::FOLDER),
    };
    for sse in [&first, &second] {
        let query = sse.messages.strip_prefix(&path);
        let query = query.unwrap_or_else(|| panic!("{}", sse.messages));
        let (_, id) = query.split_once('=').unwrap();
        // 128 bits, no mínimo em Base64.
        assert!(id.len() >= 22, "{id}");
    }
    assert_ne!(first.messages, second.messages);
}

async fn answers_go_only_to_their_connection(mode: Mode) {
    let server = start(mode).await;
    let (mut first, _) = Sse::connect(&server.mcp()).await;
    let (mut second, _) = Sse::connect(&server.mcp()).await;
    for index in 0..5 {
        let (one, two) = (format!("first-{index}"), format!("second-{index}"));
        first
            .post(message(json!(one), "ping", json!({})))
            .send()
            .await;
        second
            .post(message(json!(two), "ping", json!({})))
            .send()
            .await;
        assert_eq!(first.events.message().await["id"], one);
        assert_eq!(second.events.message().await["id"], two);
    }
}

/// RF-24.
async fn closing_the_connection_ends_the_session(mode: Mode) {
    let server = start(mode).await;
    let (sse, _) = Sse::connect(&server.mcp()).await;
    let post = sse.post(notification("notifications/initialized"));
    assert_eq!(post.send().await.status, 202);

    // O endereço de mensagens continua conhecido depois da conexão.
    let messages = sse.messages.clone();
    drop(sse);
    let mut other = Sse::open(&server.mcp()).await;
    other.messages = messages;
    eventually("a sessão continuou aberta", async || {
        let post = other.post(notification("notifications/initialized"));
        (post.send().await.status == 404).then_some(())
    })
    .await;
}

async fn unknown_session_is_refused(mode: Mode) {
    let server = start(mode).await;
    let ping = || message(json!(1), "ping", json!({}));
    let reply = server
        .mcp()
        .http(Method::POST, "/messages")
        .header("content-type", "application/json")
        .body(ping())
        .send()
        .await;
    assert_eq!(reply.status, 400, "{reply:#?}");

    let mut sse = Sse::open(&server.mcp()).await;
    let (path, id) = sse.messages.rsplit_once('=').unwrap();
    sse.messages = format!("{path}={}", "0".repeat(id.len()));
    let reply = sse.post(ping()).send().await;
    assert_eq!(reply.status, 404, "{reply:#?}");
}

async fn change_notices_reach_the_connection(mode: Mode) {
    let server = start(mode).await;
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    sse.request("prompts/list", json!({})).await.unwrap();
    server.content().write("prompts/new.md", "New.");
    sse.notice("notifications/prompts/list_changed").await;
}

/// Nenhuma lista foi pedida antes da mudança.
async fn change_right_after_the_connection_is_not_lost(mode: Mode) {
    let server = start(mode).await;
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    server.content().write("prompts/new.md", "New.");
    sse.notice("notifications/prompts/list_changed").await;
    let list = sse.request("prompts/list", json!({})).await.unwrap();
    assert_eq!(list["prompts"].as_array().unwrap().len(), 2);
}

/// RF-30.
async fn newer_versions_are_negotiated(mode: Mode) {
    let server = start(mode).await;
    for (requested, negotiated) in [
        (HTTP_SSE, HTTP_SSE),
        ("2025-03-26", "2025-03-26"),
        ("2025-06-18", "2025-06-18"),
        ("2025-11-25", "2025-11-25"),
        ("2026-07-28", "2025-11-25"),
        ("2099-01-01", "2025-11-25"),
    ] {
        let mut sse = Sse::open(&server.mcp()).await;
        let params = initialize_params(requested);
        let info = sse.request("initialize", params).await.unwrap();
        assert_eq!(info["protocolVersion"], negotiated, "{requested}");
        // `title` só existe a partir de 2025-06-18.
        let has_title = info["serverInfo"].get("title").is_some();
        assert_eq!(has_title, negotiated >= "2025-06-18", "{info}");
        let list = sse.request("prompts/list", json!({})).await.unwrap();
        assert_eq!(list["prompts"][0]["name"], "hello");
    }
}

/// RF-28: a resposta vai pela conexão, e não no POST.
async fn accept_is_not_checked_in_messages(mode: Mode) {
    let server = start(mode).await;
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    for accept in ["text/html", "application/json;q=0", "*/*;q=0"] {
        let ping = message(json!(accept), "ping", json!({}));
        let reply = sse.post(ping).header("accept", accept).send().await;
        assert_eq!(reply.status, 202, "{accept}: {reply:#?}");
        assert_eq!(sse.events.message().await["id"], accept);
    }
}

/// 001, encerramento.
async fn connections_do_not_delay_the_exit(mode: Mode) {
    let server = start(mode).await;
    let (mut sse, _) = Sse::connect(&server.mcp()).await;
    let started = Instant::now();
    let exit = server.stop().await;
    assert!(started.elapsed() < Duration::from_secs(3), "{exit:#?}");
    assert_eq!(exit.status.code(), Some(0), "{exit:#?}");
    sse.events.assert_closed().await;
}
