//! RAM e espera sob clientes que não colaboram (001 RF-03, 004 RF-03, RF-11 e
//! RF-29), e o registro de rotas que não existem (010 RF-14).

#[macro_use]
mod common;

use std::{
    io::{Read, Write},
    net::TcpStream,
    time::{Duration, Instant},
};

use common::{
    Content, Mode, Server,
    mcp::{Sse, message},
};
use reqwest::Response;
use serde_json::{Value, json};
use tokio::time::sleep;

mcp_tests! {
    once: [
        long_subscriptions_use_little_memory,
        many_subscriptions_share_a_memory_limit,
        pending_messages_use_little_memory,
        pending_tool_answers_use_little_memory,
        stalled_large_bodies_do_not_block_the_others,
        unknown_routes_are_logged_without_the_path,
    ]
}

fn assert_grown(server: &Server, before: u64, limit_mib: u64) {
    let used = server.resident_memory().saturating_sub(before) / 1024;
    assert!(used < limit_mib, "{used} MiB");
}

/// 004 RF-11: 256 URIs de quase 4 KB em cada assinatura.
async fn long_subscriptions_use_little_memory() {
    let content = Content::new().file("prompts/a.md", "x");
    let server = Mode::Single.builder(content).start().await;
    let endpoint = server.mcp();
    endpoint.list("prompts").await;
    let before = server.resident_memory();
    let mut open = Vec::new();
    let path = vec!["a".repeat(200); 19].join("/");
    for channel in 0..20 {
        let uris = (0..256).map(|uri| format!("wlm://resources/{channel}-{uri}-{path}"));
        let params = json!({"notifications": {"resourceSubscriptions": Vec::from_iter(uris)}});
        let request = endpoint.call("subscriptions/listen", params);
        // Recusar também serve.
        open.push(request.open().await);
    }
    sleep(Duration::from_millis(500)).await;
    assert_grown(&server, before, 16);
}

/// Assina 256 URIs em nome do cliente `ip`. `None` se faltar espaço.
async fn subscribe(server: &Server, ip: &str, channel: usize, width: usize) -> Option<Response> {
    let uris = (0..256).map(|uri| format!("wlm://resources/{channel}-{uri:0>width$}"));
    let params = json!({"notifications": {"resourceSubscriptions": Vec::from_iter(uris)}});
    let request = server.mcp().call("subscriptions/listen", params);
    let response = request.header("x-forwarded-for", ip).open().await;
    match response.status().as_u16() {
        200 => Some(response),
        503 => {
            assert_eq!(response.headers()["retry-after"], "5");
            None
        }
        status => panic!("{status}"),
    }
}

/// 004 RF-11: assinaturas dentro do limite de cada uma, até a parte de cada
/// cliente e o teto do processo.
async fn many_subscriptions_share_a_memory_limit() {
    const CLIENTS: [&str; 3] = ["45.80.10.1", "45.80.10.2", "45.80.10.3"];
    // URIs curtas, que custam mais pelas estruturas, e longas, pelo texto.
    for width in [10, 230] {
        let content = Content::new().file("prompts/a.md", "x");
        let server = Mode::Single.builder(content).start().await;
        server.mcp().list("prompts").await;
        let before = server.resident_memory();
        let mut open = Vec::new();
        let mut accepted = [0; CLIENTS.len()];
        for (client, ip) in CLIENTS.into_iter().enumerate() {
            for channel in 0..50 {
                let response = subscribe(&server, ip, client * 50 + channel, width).await;
                accepted[client] += usize::from(response.is_some());
                open.extend(response);
            }
        }
        // O primeiro para na parte dele, que o segundo também consegue. Para o
        // terceiro só resta o que sobrou do teto do processo.
        let [first, second, third] = accepted;
        assert!(first < 50 && first == second, "{accepted:?}");
        assert!(third < first && open.len() >= 16, "{accepted:?}");
        sleep(Duration::from_millis(500)).await;
        assert_grown(&server, before, 16);
        // Quem acompanha só listas não depende desse espaço.
        let filter = json!({"promptsListChanged": true});
        let (lists, _) = server.mcp().listen(json!(1), filter).await;

        // Todo o espaço volta quando os clientes caem, também para outros.
        drop((open, lists));
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut open = Vec::new();
        for ip in ["45.80.10.4", CLIENTS[0]] {
            for channel in 0..first {
                open.push(loop {
                    if let Some(response) = subscribe(&server, ip, channel, width).await {
                        break response;
                    }
                    assert!(Instant::now() < deadline);
                    sleep(Duration::from_millis(50)).await;
                });
            }
        }
    }
}

/// Conexões SSE cujo cliente não lê, ocupadas com uma resposta grande.
async fn stalled(server: &Server, count: usize, body: impl Fn(usize) -> Value) -> Vec<Sse> {
    let mut open = Vec::new();
    for _ in 0..count {
        let sse = Sse::open(&server.mcp()).await;
        let large = json!({"uri": "wlm://resources/large.txt"});
        sse.post(message(json!(0), "resources/read", large))
            .send()
            .await
            .assert_accepted();
        for id in 1..32 {
            // Recusar por falta de lugar também serve.
            sse.post(body(id)).send().await;
        }
        open.push(sse);
    }
    sleep(Duration::from_millis(500)).await;
    open
}

/// 004 RF-29: 32 mensagens pendentes de até 16 KiB não contam no teto global.
async fn pending_messages_use_little_memory() {
    let content = Content::new()
        .file("prompts/a.md", "---\narguments:\n  - name: a\n---\n{{a}}")
        .file("resources/large.txt", vec![b'x'; 16 * 1024 * 1024]);
    let server = Mode::Single.builder(content).start().await;
    server.mcp().list("prompts").await;
    let before = server.resident_memory();
    let text = "z".repeat(16_000);
    let _open = stalled(&server, 60, |id| {
        let params = json!({"name": "a", "arguments": {"a": text}});
        message(json!(id), "prompts/get", params)
    })
    .await;
    assert_grown(&server, before, 16);
}

/// O mesmo com as respostas de tools, que não esperam o cliente ler.
async fn pending_tool_answers_use_little_memory() {
    let content = Content::new()
        .file("skills/a/SKILL.md", "---\nname: a\ndescription: x\n---\n")
        .file("skills/a/text.txt", vec![b'x'; 400_000])
        .file("resources/large.txt", vec![b'x'; 16 * 1024 * 1024]);
    let server = Mode::Single.builder(content).start().await;
    server.mcp().list("tools").await;
    let before = server.resident_memory();
    let _open = stalled(&server, 20, |id| {
        let arguments = json!({"name": "a", "file": "text.txt"});
        let params = json!({"name": "read_skill", "arguments": arguments});
        message(json!(id), "tools/call", params)
    })
    .await;
    assert_grown(&server, before, 32);
}

/// 004 RF-03: poucos bytes não podem reservar o teto global por 30 s.
async fn stalled_large_bodies_do_not_block_the_others() {
    let content = Content::new().file("prompts/a.md", "x");
    let server = Mode::Single.builder(content).start().await;
    let mut open = Vec::new();
    for _ in 0..8 {
        let mut stream = TcpStream::connect(server.address).unwrap();
        let head = "POST /mcp HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\n\
                    Content-Length: 1048576\r\n\r\n";
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&vec![b' '; 17 * 1024]).unwrap();
        stream.set_nonblocking(true).unwrap();
        // Ainda sem resposta.
        assert!(stream.read(&mut [0]).is_err());
        open.push(stream);
    }
    sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let params = json!({"name": "a", "arguments": {"unused": "z".repeat(20_000)}});
    server
        .mcp()
        .call("prompts/get", params)
        .send()
        .await
        .result();
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
}

async fn unknown_routes_are_logged_without_the_path() {
    let server = Mode::Single.builder(Content::new()).start().await;
    let get = |path: &str| server.raw(&format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n"));
    assert!(get("/healthz").starts_with("http/1.1 200"));
    assert!(get("/secret-in-the-path?a=b").starts_with("http/1.1 404"));
    let event = server.wait_event("request").await;
    assert_eq!(
        (&event["result"], &event["status"], &event["http_method"]),
        (&json!("refused"), &json!(404), &json!("GET"))
    );
    assert_eq!(event["client_ip"], "127.0.0.1");
    let logs = server.logs();
    let requests = logs.iter().filter(|event| event["event"] == "request");
    assert_eq!(requests.count(), 1);
    assert!(!json!(logs).to_string().contains("secret-in-the-path"));
}
