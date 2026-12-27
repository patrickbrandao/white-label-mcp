//! Prazos fixos do produto, sem variável que os encurte. Os testes rodam juntos:
//! o arquivo leva o tempo do mais longo, cerca de 30 s. Por isso, na verificação
//! rápida, ele só roda quando muda o módulo que controla os prazos.
//!
//! verify: transport

#[macro_use]
mod common;

use std::{
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

use common::{Content, Mode};
use serde_json::json;

mcp_tests! {
    ignore = "aguarda a tarefa 015";
    once: [
        slow_body_is_refused,
        refusals_do_not_wait_for_the_body,
        open_subscription_receives_comments,
    ]
}

fn request(headers: &str) -> String {
    format!(
        "POST /mcp HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\
         accept: application/json, text/event-stream\r\ncontent-length: 1000\r\n{headers}\r\n"
    )
}

/// 001 RF-06: 30 s para o corpo inteiro, mesmo que ele continue chegando.
async fn slow_body_is_refused() {
    let server = Mode::Single.builder(Content::new()).start().await;
    let address = server.address;
    let slow = tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        stream.write_all(request("").as_bytes()).unwrap();
        let started = Instant::now();
        let mut response = Vec::new();
        let mut buffer = [0; 1024];
        while started.elapsed() < Duration::from_secs(40) {
            // Um byte por segundo, até o servidor desistir.
            let _ = stream.write_all(b" ");
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(size) => response.extend_from_slice(&buffer[..size]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
        (started.elapsed(), String::from_utf8(response).unwrap())
    });
    let (elapsed, response) = slow.await.unwrap();
    assert!(response.starts_with("HTTP/1.1 408"), "{response:?}");
    let range = Duration::from_secs(28)..Duration::from_secs(35);
    assert!(range.contains(&elapsed), "{elapsed:?}");
}

/// 001 RF-06: `Origin` e token são conferidos antes do corpo.
async fn refusals_do_not_wait_for_the_body() {
    let builder = Mode::Single.builder(Content::new());
    let server = builder.env("WLM_TOKEN", "token").start().await;
    let started = Instant::now();
    let reply = server.raw(&request("authorization: Bearer wrong\r\n"));
    assert!(reply.starts_with("http/1.1 401"), "{reply}");
    let reply = server.raw(&request("origin: https://evil.example\r\n"));
    assert!(reply.starts_with("http/1.1 403"), "{reply}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// 004 RF-11: um comentário a cada 15 s.
async fn open_subscription_receives_comments() {
    let server = Mode::Single.builder(Content::new()).start().await;
    let filter = json!({"promptsListChanged": true});
    let (mut events, _) = server.mcp().listen(json!(1), filter).await;
    events.comment(Duration::from_secs(20)).await;
}
