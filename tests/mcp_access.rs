//! O que protege a rota antes do protocolo: `Origin`, CORS, IP do cliente,
//! tamanho do corpo e sigilo do log (004 RF-02 e RF-03, 008 RF-10 a RF-20 e
//! 010 RF-14 a RF-16). O prazo do corpo está em `mcp_slow.rs`.

#[macro_use]
mod common;

use common::{
    Builder, Content, Mode, Server,
    mcp::{Endpoint, HTTP_SSE, MODERN, Session, Sse, message},
};
use reqwest::Method;
use serde_json::{Value, json};

mcp_tests! {
    ignore = "aguarda a tarefa 015";
    both_modes: [
        local_origins_are_accepted_by_default,
        listed_origins_replace_the_default,
        refused_origin_reaches_no_route,
        accepted_origins_receive_cors_headers,
        client_address_follows_the_trusted_proxies,
        untrusted_peer_headers_are_ignored,
        body_is_limited_to_one_mebibyte,
        request_log_has_the_expected_fields,
        request_data_stays_out_of_the_log,
    ]
}

const BODY_MAX: usize = 1024 * 1024;

fn builder(mode: Mode) -> Builder {
    let content = Content::new()
        .file(
            "prompts/echo.md",
            "---\ndescription: E\narguments:\n  - name: text\n---\n{{text}}",
        )
        .file("resources/note.txt", "body-of-the-note");
    mode.builder(content)
}

async fn list_status(endpoint: &Endpoint) -> u16 {
    let request = endpoint.call("prompts/list", json!({}));
    request.send().await.status.as_u16()
}

/// 008 RF-10 e RF-11.
async fn local_origins_are_accepted_by_default(mode: Mode) {
    let server = builder(mode).start().await;
    let endpoint = server.mcp();
    assert_eq!(list_status(&endpoint).await, 200);
    for origin in [
        "http://localhost",
        "http://localhost:3000",
        "https://localhost:8443",
        "http://127.0.0.1:6274",
        "http://[::1]:3000",
    ] {
        let status = list_status(&endpoint.with("origin", origin)).await;
        assert_eq!(status, 200, "{origin}");
    }
    for origin in [
        "https://example.com",
        "http://localhost.example.com",
        "http://example.com/localhost",
        "http://127.0.0.1.example.com",
        "http://localhost@example.com",
        "http://192.168.0.10",
        "null",
        "localhost",
        "",
    ] {
        let status = list_status(&endpoint.with("origin", origin)).await;
        assert_eq!(status, 403, "{origin:?}");
    }
}

async fn listed_origins_replace_the_default(mode: Mode) {
    let origins = "https://app.example.com,http://intranet:8080";
    let builder = builder(mode).env("WLM_ALLOWED_ORIGINS", origins);
    let server = builder.start().await;
    let endpoint = server.mcp();
    assert_eq!(list_status(&endpoint).await, 200);
    for (origin, expected) in [
        ("https://app.example.com", 200),
        ("http://intranet:8080", 200),
        ("http://app.example.com", 403),
        ("https://app.example.com:8443", 403),
        ("https://app.example.com.evil.net", 403),
        ("https://evil-app.example.com", 403),
        ("http://intranet", 403),
        ("http://localhost:3000", 403),
        ("null", 403),
    ] {
        let status = list_status(&endpoint.with("origin", origin)).await;
        assert_eq!(status, expected, "{origin}");
    }
}

/// 004 RF-02, em todas as rotas e métodos.
async fn refused_origin_reaches_no_route(mode: Mode) {
    let server = builder(mode).start().await;
    let endpoint = server.mcp();
    let session = Session::open(&endpoint, "2025-11-25").await;
    let (sse, _) = Sse::connect(&endpoint).await;
    let ping = message(json!(1), "ping", json!({}));
    for request in [
        endpoint.initialize("2025-11-25"),
        session.post(ping.clone()),
        session.get(),
        session.delete(),
        sse.post(ping),
        endpoint.http(Method::GET, "/sse"),
        endpoint
            .http(Method::OPTIONS, "/mcp")
            .header("access-control-request-method", "POST"),
    ] {
        let reply = request
            .header("origin", "https://evil.example")
            .send()
            .await;
        assert_eq!(reply.status, 403, "{reply:#?}");
        assert_eq!(reply.header("access-control-allow-origin"), None);
    }
    assert!(session.is_alive().await);
}

/// 008 RF-12: o que um navegador exige para usar as versões novas e antigas.
async fn accepted_origins_receive_cors_headers(mode: Mode) {
    const ORIGIN: &str = "https://app.example.com";
    // O navegador não envia o token na consulta prévia.
    let builder = builder(mode).env("WLM_ALLOWED_ORIGINS", ORIGIN);
    let server = builder.env("WLM_TOKEN", "global-token").start().await;
    let endpoint = server.mcp().with("origin", ORIGIN);
    let list = |reply: &common::mcp::Reply, name: &str| -> Vec<String> {
        let value = reply.header(name).unwrap_or_default().to_ascii_lowercase();
        value
            .split(',')
            .map(|item| item.trim().to_owned())
            .collect()
    };

    let needed = [
        "authorization",
        "content-type",
        "mcp-protocol-version",
        "mcp-session-id",
        "mcp-method",
        "mcp-name",
    ];
    for (path, methods) in [
        ("/mcp", ["post", "get", "delete"].as_slice()),
        ("/sse", &["get"]),
        ("/messages", &["post"]),
    ] {
        let reply = endpoint
            .http(Method::OPTIONS, path)
            .header("access-control-request-method", &methods[0].to_uppercase())
            .header("access-control-request-headers", &needed.join(","))
            .send()
            .await;
        assert!(reply.status.is_success(), "{path}: {reply:#?}");
        assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN));
        let allowed = list(&reply, "access-control-allow-methods");
        for method in methods {
            assert!(allowed.contains(&(*method).to_owned()), "{reply:#?}");
        }
        let allowed = list(&reply, "access-control-allow-headers");
        for name in needed {
            assert!(allowed.contains(&name.to_owned()), "{name}: {reply:#?}");
        }
    }

    let endpoint = endpoint.token("global-token");
    let reply = endpoint.initialize("2025-11-25").send().await;
    assert_eq!(reply.status, 200, "{reply:#?}");
    assert_eq!(reply.header("access-control-allow-origin"), Some(ORIGIN));
    // Sem isso, um cache serviria a resposta de uma origem a outra.
    assert!(list(&reply, "vary").contains(&"origin".to_owned()));
    // Sem isso, o cliente não consegue ler o identificador da sessão.
    let exposed = list(&reply, "access-control-expose-headers");
    assert!(exposed.contains(&"mcp-session-id".to_owned()), "{reply:#?}");

    // Sem `Origin`, não é um navegador.
    let reply = server
        .mcp()
        .token("global-token")
        .call("prompts/list", json!({}));
    let reply = reply.send().await;
    assert_eq!(reply.header("access-control-allow-origin"), None);
}

/// Envia uma requisição reconhecível e devolve os três campos de IP dela.
async fn address(server: &Server, index: usize, headers: &[(&'static str, &str)]) -> [String; 3] {
    let name = format!("probe-{index}");
    let mut request = server.mcp().call("prompts/get", json!({"name": name}));
    for (header, value) in headers {
        request = request.also(header, value);
    }
    request.send().await;
    let event = server
        .wait_log(&name, |event| {
            event.get("client_ip").is_some() && has_value(event, &name)
        })
        .await;
    ["client_ip", "client_ip_source", "peer_ip"].map(|key| {
        let text = event[key].as_str();
        text.unwrap_or_else(|| panic!("{key}: {event}")).to_owned()
    })
}

fn has_value(event: &Value, text: &str) -> bool {
    let fields = event.as_object().unwrap();
    fields.values().any(|value| value == text)
}

/// 008 RF-16 a RF-20. A conexão dos testes vem de 127.0.0.1, uma das faixas
/// confiáveis por padrão.
async fn client_address_follows_the_trusted_proxies(mode: Mode) {
    const FORWARDED: &str = "x-forwarded-for";
    const REAL: &str = "x-real-ip";
    let server = builder(mode).start().await;
    let many = format!("{}45.80.10.20", "6.6.6.6, ".repeat(29));
    let private: Vec<_> = (1..=40).map(|n| format!("10.0.0.{n}")).collect();
    let private = private.join(", ");
    for (index, (headers, client, source)) in [
        (
            vec![(FORWARDED, "6.6.6.6, 45.80.10.20")],
            "45.80.10.20",
            FORWARDED,
        ),
        (
            vec![(FORWARDED, "45.80.10.20, 172.18.0.5, 10.0.0.1")],
            "45.80.10.20",
            FORWARDED,
        ),
        // Todas as ocorrências contam, na ordem em que chegaram.
        (
            vec![(FORWARDED, "6.6.6.6"), (FORWARDED, "45.80.10.20, 10.0.0.1")],
            "45.80.10.20",
            FORWARDED,
        ),
        (
            vec![(FORWARDED, "10.1.1.1, 10.2.2.2")],
            "10.1.1.1",
            FORWARDED,
        ),
        (vec![(FORWARDED, many.as_str())], "45.80.10.20", FORWARDED),
        // Além de 30 entradas, as da esquerda são descartadas.
        (vec![(FORWARDED, private.as_str())], "10.0.0.11", FORWARDED),
        (
            vec![(FORWARDED, "45.80.10.20:5000")],
            "45.80.10.20",
            FORWARDED,
        ),
        (
            vec![(FORWARDED, "::ffff:45.80.10.20")],
            "45.80.10.20",
            FORWARDED,
        ),
        (
            vec![(FORWARDED, "[2804:abc::1]:443")],
            "2804:abc::1",
            FORWARDED,
        ),
        // RF-17.
        (vec![(REAL, "45.80.10.21")], "45.80.10.21", REAL),
        (
            vec![(FORWARDED, "6.6.6.6, unknown"), (REAL, "45.80.10.21")],
            "45.80.10.21",
            REAL,
        ),
        (vec![(REAL, "45.80.10.21, 6.6.6.6")], "127.0.0.1", "tcp"),
        (vec![], "127.0.0.1", "tcp"),
        // RF-19.
        (
            vec![
                ("forwarded", "for=6.6.6.6"),
                ("cf-connecting-ip", "6.6.6.6"),
            ],
            "127.0.0.1",
            "tcp",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let found = address(&server, index, &headers).await;
        assert_eq!(found, [client, source, "127.0.0.1"], "{headers:?}");
    }
}

/// 008 RF-13 e RF-15.
async fn untrusted_peer_headers_are_ignored(mode: Mode) {
    let builder = builder(mode).env("TRUSTED_PROXIES", "172.30.0.2/32");
    let server = builder.start().await;
    let headers = [("x-forwarded-for", "6.6.6.6"), ("x-real-ip", "6.6.6.6")];
    let found = address(&server, 0, &headers).await;
    assert_eq!(found, ["127.0.0.1", "tcp", "127.0.0.1"]);
}

/// 004 RF-03.
async fn body_is_limited_to_one_mebibyte(mode: Mode) {
    let server = builder(mode).start().await;
    let endpoint = server.mcp();
    let session = Session::open(&endpoint, "2025-11-25").await;
    let (sse, _) = Sse::connect(&endpoint).await;
    // Espaços no fim não mudam o JSON.
    let padded = |size: usize| {
        let mut body = message(json!(1), "ping", json!({}))
            .to_string()
            .into_bytes();
        body.resize(size, b' ');
        body
    };
    let reply = session.post(padded(BODY_MAX)).send().await;
    assert_eq!(reply.status, 200);
    assert_eq!(reply.message()["result"], json!({}));
    assert_eq!(
        sse.post(padded(BODY_MAX)).send().await.status,
        202,
        "{HTTP_SSE}"
    );

    // Só com os cabeçalhos: a recusa não espera o corpo, que o cliente talvez
    // nem envie. As rotas respondem igual.
    let base = match mode {
        Mode::Single => String::new(),
        Mode::Multi => format!("/{}", common::FOLDER),
    };
    let head = |path: &str, extra: &str| {
        server.raw(&format!(
            "POST {path} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\
             accept: application/json, text/event-stream\r\n{extra}\r\n"
        ))
    };
    let session_headers = format!(
        "mcp-protocol-version: 2025-11-25\r\nmcp-session-id: {}\r\n",
        session.id
    );
    let modern_headers = format!("mcp-protocol-version: {MODERN}\r\nmcp-method: prompts/list\r\n");
    let length = format!("content-length: {}\r\n", BODY_MAX + 1);
    for headers in [session_headers.clone(), modern_headers, String::new()] {
        let reply = head(&format!("{base}/mcp"), &format!("{headers}{length}"));
        assert!(reply.starts_with("http/1.1 413"), "{reply}");
    }
    let reply = head(&sse.messages, &length);
    assert!(reply.starts_with("http/1.1 413"), "{reply}");

    // Sem anunciar o tamanho, o limite vale para o que chegar.
    let chunk = format!("{:x}\r\n{}\r\n", BODY_MAX + 1, " ".repeat(BODY_MAX + 1));
    let request = format!("{session_headers}transfer-encoding: chunked\r\n\r\n{chunk}");
    let reply = head(&format!("{base}/mcp"), &request);
    assert!(reply.starts_with("http/1.1 413"), "{reply}");
    assert!(session.is_alive().await);
}

/// 010 RF-14. Só os campos de IP têm nome definido na spec; dos outros, conta o
/// valor.
async fn request_log_has_the_expected_fields(mode: Mode) {
    let server = builder(mode).start().await;
    let endpoint = server.mcp();
    let request = |name: &str| endpoint.call("prompts/get", json!({"name": name}));
    request("echo").send().await.result();
    let event = server
        .wait_log("requisição", |event| {
            event.get("client_ip").is_some() && has_value(event, "prompts/get")
        })
        .await;
    for value in ["echo", MODERN] {
        assert!(has_value(&event, value), "falta {value}: {event}");
    }
    // A duração, sem contar o horário.
    let mut fields = event.as_object().unwrap().iter();
    assert!(fields.any(|(key, value)| key != "ts" && value.is_number()));
    let label = match mode {
        Mode::Single => "white-label-mcp",
        Mode::Multi => common::FOLDER,
    };
    assert_eq!(event["server"], label);

    // RF-16.
    request(&"long".repeat(1000)).send().await;
    let event = server
        .wait_log("nome longo", |event| {
            event.get("client_ip").is_some() && event.to_string().contains("longlong")
        })
        .await;
    for value in event.as_object().unwrap().values() {
        let size = value.as_str().map_or(0, |text| text.chars().count());
        assert!(size <= 256, "{size}: {event}");
    }
}

/// 008 RF-07 e 010 RF-15, em nível `debug`.
async fn request_data_stays_out_of_the_log(mode: Mode) {
    const TOKEN: &str = "s3cret-token";
    let server = builder(mode).env("WLM_TOKEN", TOKEN).start().await;
    let endpoint = server.mcp().token(TOKEN);
    let params = json!({"name": "echo", "arguments": {"text": "s3cret-argument"}});
    let session = Session::open(&endpoint, "2025-11-25").await;
    for request in [
        endpoint.call("prompts/get", params.clone()),
        session.call("prompts/get", params),
        endpoint.call("resources/read", json!({"uri": "wlm://resources/note.txt"})),
        server
            .mcp()
            .token("s3cret-wrong")
            .call("prompts/list", json!({})),
        // Inválidas, para passar também pelas mensagens de erro.
        endpoint.post(b"{\"s3cret-broken".to_vec()),
        endpoint
            .call(
                "prompts/get",
                json!({"name": "echo", "arguments": "s3cret-type"}),
            )
            .header("mcp-method", "tools/call"),
    ] {
        request.send().await;
    }
    let exit = server.stop().await;
    let seen = |event: &&Value| has_value(event, "prompts/get");
    assert!(exit.logs.iter().any(|event| seen(&event)), "{exit:#?}");
    let text = format!("{exit:?}");
    assert!(!text.contains("s3cret"), "{exit:#?}");
    assert!(!text.contains("body-of-the-note"), "{exit:#?}");
    // O identificador de sessão vale como credencial.
    assert!(!text.contains(&session.id), "{exit:#?}");
}
