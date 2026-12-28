//! Versão 2026-07-28: `server/discover`, cabeçalhos obrigatórios, erros,
//! validade dos resultados e assinaturas (004 RF-01 e RF-06 a RF-11).

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    Content, Mode,
    mcp::{
        HEADER_MISMATCH, INVALID_PARAMS, META_CAPABILITIES, META_SERVER, META_SUBSCRIPTION,
        META_VERSION, METHOD_NOT_FOUND, MODERN, PARSE_ERROR, Request, UNSUPPORTED_VERSION,
        notification,
    },
};
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        discover_describes_the_server,
        results_are_complete_and_identified,
        validity_follows_the_refresh_interval,
        headers_must_match_the_body,
        notifications_are_accepted_without_the_checks,
        header_names_ignore_case,
        encoded_name_is_decoded,
        required_metadata_is_checked,
        unsupported_version_lists_the_supported_ones,
        unknown_methods_are_not_found,
        requests_have_no_session,
        malformed_body_is_refused,
        subscription_delivers_only_what_was_asked,
        change_right_after_the_acknowledgement_is_not_lost,
        subscription_follows_resources,
        subscription_limits_the_uris,
        subscription_ends_with_the_server,
    ]
}

const NOTE: &str = "wlm://resources/note.txt";
const TOOL: &str = "description: Echo\ncommand: [\"echo\", \"hi\"]\n";

fn content() -> Content {
    Content::new()
        .file("INSTRUCTIONS.md", "Use the prompts.\n")
        .file(
            "server.yaml",
            "name: acme\ntitle: Acme support\nversion: 1.2.0\n",
        )
        .file("prompts/hello.md", "Hello.")
        .file("resources/note.txt", "A note.")
        .file("tools/echo.yaml", TOOL)
}

fn encode(text: &str) -> String {
    format!("=?base64?{}?=", STANDARD.encode(text))
}

/// Versões do Streamable HTTP; a 2024-11-05 usa outro transporte.
fn assert_supported(versions: &Value) {
    let mut versions: Vec<_> = versions.as_array().unwrap().iter().collect();
    versions.sort_by_key(|version| version.as_str());
    let expected = ["2025-03-26", "2025-06-18", "2025-11-25", MODERN];
    assert_eq!(versions, expected);
}

async fn discover_describes_the_server(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    let result = endpoint.call("server/discover", json!({})).send().await;
    let result = result.result();
    assert_supported(&result["supportedVersions"]);
    let instructions = result["instructions"].as_str().unwrap();
    assert_eq!(instructions.trim_end(), "Use the prompts.");
    let info = &result["_meta"][META_SERVER];
    assert_eq!(info["name"], "acme");
    assert_eq!(info["title"], "Acme support");
    assert_eq!(info["version"], "1.2.0");
    let capabilities = &result["capabilities"];
    for kind in ["tools", "prompts", "resources"] {
        assert_eq!(capabilities[kind]["listChanged"], true, "{result}");
    }
    assert_eq!(capabilities["resources"]["subscribe"], true, "{result}");
    assert!(capabilities.get("logging").is_none(), "{result}");
    assert!(capabilities.get("completions").is_none(), "{result}");

    let server = mode.builder(Content::new()).start().await;
    let result = server.mcp().call("server/discover", json!({})).send().await;
    assert!(result.result().get("instructions").is_none());
}

/// RF-10.
async fn results_are_complete_and_identified(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    for (method, params, cacheable) in [
        ("server/discover", json!({}), true),
        ("tools/list", json!({}), true),
        ("prompts/list", json!({}), true),
        ("resources/list", json!({}), true),
        ("resources/templates/list", json!({}), true),
        ("resources/read", json!({"uri": NOTE}), true),
        ("prompts/get", json!({"name": "hello"}), false),
    ] {
        let result = endpoint.call(method, params).send().await.result();
        assert_eq!(result["resultType"], "complete", "{method}: {result}");
        let info = &result["_meta"][META_SERVER];
        assert_eq!(info["name"], "acme", "{method}: {result}");
        assert_eq!(info["version"], "1.2.0", "{method}: {result}");
        if cacheable {
            assert_eq!(result["ttlMs"], 30_000, "{method}: {result}");
            assert_eq!(result["cacheScope"], "private", "{method}: {result}");
        }
    }
    let templates = endpoint.call("resources/templates/list", json!({}));
    let templates = templates.send().await.result();
    assert_eq!(templates["resourceTemplates"], json!([]));
}

async fn validity_follows_the_refresh_interval(mode: Mode) {
    for (name, value, expected) in [
        ("WLM_REFRESH_INTERVAL", "1500ms", 1500),
        ("WLM_REFRESH_INTERVAL", "2m", 120_000),
        ("WLM_REFRESH_MODE", "off", 30_000),
    ] {
        let server = mode.builder(content()).env(name, value).start().await;
        let request = server.mcp().call("prompts/list", json!({}));
        assert_eq!(request.send().await.result()["ttlMs"], expected);
    }
    // Sem checagem, o intervalo configurado não diz nada.
    let builder = mode.fast(content()).env("WLM_REFRESH_MODE", "off");
    let server = builder.start().await;
    let request = server.mcp().call("prompts/list", json!({}));
    assert_eq!(request.send().await.result()["ttlMs"], 30_000);
}

/// RF-07. Cada caso altera uma requisição que, sem a mudança, seria aceita.
async fn headers_must_match_the_body(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    let get = || endpoint.call("prompts/get", json!({"name": "hello"}));
    let read = || endpoint.call("resources/read", json!({"uri": NOTE}));
    let list = || endpoint.call("prompts/list", json!({}));
    for request in [get(), read(), list()] {
        request.send().await.result();
    }

    let cases: Vec<(&str, Request)> = vec![
        ("sem versão", list().without("mcp-protocol-version")),
        (
            "outra versão",
            list().header("mcp-protocol-version", "2025-11-25"),
        ),
        (
            "versão no corpo",
            list().meta(META_VERSION, json!("2025-11-25")),
        ),
        ("sem método", list().without("mcp-method")),
        ("outro método", list().header("mcp-method", "tools/list")),
        (
            "caixa do método",
            list().header("mcp-method", "Prompts/List"),
        ),
        ("sem nome", get().without("mcp-name")),
        ("outro nome", get().header("mcp-name", "other")),
        ("caixa do nome", get().header("mcp-name", "Hello")),
        ("sem URI", read().without("mcp-name")),
        (
            "outra URI",
            read().header("mcp-name", "wlm://resources/other.txt"),
        ),
        (
            "nome codificado",
            get().header("mcp-name", &encode("other")),
        ),
        (
            "Base64 inválido",
            get().header("mcp-name", "=?base64?###?="),
        ),
    ];
    for (case, request) in cases {
        let reply = request.send().await;
        assert_eq!(reply.status, 400, "{case}: {reply:#?}");
        assert_eq!(reply.error()["code"], HEADER_MISMATCH, "{case}: {reply:#?}");
    }

    // O nome só é exigido nos três métodos que têm um.
    list().header("mcp-name", "anything").send().await.result();
}

/// RF-07: não há a quem devolver um erro.
async fn notifications_are_accepted_without_the_checks(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    let bare = notification("notifications/cancelled");
    let mut described = bare.clone();
    described["params"] = json!({"_meta": {META_VERSION: MODERN}});
    for body in [bare, described] {
        for method in [None, Some("notifications/cancelled"), Some("tools/list")] {
            let mut request = endpoint.post(body.clone());
            request = request.header("mcp-protocol-version", MODERN);
            if let Some(method) = method {
                request = request.header("mcp-method", method);
            }
            request.send().await.assert_accepted();
        }
    }
}

/// O cliente HTTP dos testes sempre envia os nomes em minúsculas.
async fn header_names_ignore_case(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let path = match mode {
        Mode::Single => "/mcp".to_owned(),
        Mode::Multi => format!("/{}/mcp", common::FOLDER),
    };
    let body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "prompts/get",
        "params": {
            "name": "hello",
            "_meta": {META_VERSION: MODERN, META_CAPABILITIES: {}},
        },
    })
    .to_string();
    let head = server.raw(&format!(
        "POST {path} HTTP/1.1\r\nHOST: x\r\nCONTENT-TYPE: application/json\r\n\
         ACCEPT: application/json, text/event-stream\r\nCONTENT-LENGTH: {}\r\n\
         MCP-PROTOCOL-VERSION: {MODERN}\r\nMcP-mEtHoD: prompts/get\r\n\
         MCP-NAME: hello\r\n\r\n{body}",
        body.len()
    ));
    assert!(head.starts_with("http/1.1 200"), "{head}");
}

async fn encoded_name_is_decoded(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    let request = endpoint.call("prompts/get", json!({"name": "hello"}));
    let request = request.header("mcp-name", &encode("hello"));
    request.send().await.result();
    let request = endpoint.call("resources/read", json!({"uri": NOTE}));
    let request = request.header("mcp-name", &encode(NOTE));
    request.send().await.result();

    // Um nome que não cabe em um cabeçalho: a comparação passa, e o erro é o do
    // item inexistente.
    let name = "olá, 世界";
    let params = json!({
        "name": name,
        "_meta": {META_VERSION: MODERN, META_CAPABILITIES: {}},
    });
    let request = endpoint
        .call("prompts/get", json!({"name": "hello"}))
        .body(common::mcp::message(json!(1), "prompts/get", params))
        .header("mcp-name", &encode(name));
    assert_eq!(request.send().await.error()["code"], INVALID_PARAMS);
}

/// RF-07, última frase.
async fn required_metadata_is_checked(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let list = || server.mcp().call("prompts/list", json!({}));
    for key in [META_VERSION, META_CAPABILITIES] {
        let reply = list().meta(key, Value::Null).send().await;
        reply.assert_error(400, INVALID_PARAMS);
    }
    for params in [json!({}), json!({"_meta": {}})] {
        let body = common::mcp::message(json!(1), "prompts/list", params);
        let reply = list().body(body).send().await;
        reply.assert_error(400, INVALID_PARAMS);
    }
    // A identificação do cliente é só recomendada.
    let client = "io.modelcontextprotocol/clientInfo";
    list().meta(client, Value::Null).send().await.result();
}

/// RF-08.
async fn unsupported_version_lists_the_supported_ones(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for version in ["2099-01-01", "1900-01-01", "draft"] {
        let request = server.mcp().call("server/discover", json!({}));
        let request = request
            .header("mcp-protocol-version", version)
            .meta(META_VERSION, json!(version));
        let reply = request.send().await;
        reply.assert_error(400, UNSUPPORTED_VERSION);
        let error = reply.error();
        assert_supported(&error["data"]["supported"]);
        assert_eq!(error["data"]["requested"], version);
    }
}

/// RF-09. `ping` e a assinatura antiga saíram da especificação nesta versão.
async fn unknown_methods_are_not_found(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for method in ["unknown/method", "ping", "resources/subscribe"] {
        let reply = server.mcp().call(method, json!({})).send().await;
        reply.assert_error(404, METHOD_NOT_FOUND);
        assert_eq!(reply.message()["id"], 1);
    }
}

/// A especificação manda ignorar o cabeçalho de sessão e não devolver um.
async fn requests_have_no_session(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let request = server.mcp().call("prompts/list", json!({}));
    let reply = request.header("mcp-session-id", "unknown").send().await;
    assert_eq!(reply.result()["prompts"][0]["name"], "hello");
    assert_eq!(reply.header("mcp-session-id"), None);
}

async fn malformed_body_is_refused(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let list = || server.mcp().call("prompts/list", json!({}));
    for body in ["", "{", "{\"jsonrpc\": \"2.0\", \"id\": \u{1}}"] {
        let reply = list().body(body.as_bytes().to_vec()).send().await;
        reply.assert_error(400, PARSE_ERROR);
    }
    let deep = [vec![b'['; 100_000], vec![b']'; 100_000]].concat();
    let reply = list().body(deep).send().await;
    assert_eq!(reply.status, 400);
    list().send().await.result();
}

/// RF-11: confirmação, filtro e identificador em cada aviso.
async fn subscription_delivers_only_what_was_asked(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let endpoint = server.mcp();
    for kind in ["tools", "prompts", "resources"] {
        endpoint.list(kind).await;
    }
    // O identificador volta com o mesmo tipo.
    let filter = json!({"promptsListChanged": true});
    let (mut prompts, first) = endpoint.listen(json!("listen-1"), filter.clone()).await;
    assert_eq!(first["params"]["notifications"], filter);
    let filter = json!({"toolsListChanged": true, "resourcesListChanged": true});
    let (mut others, first) = endpoint.listen(json!(42), filter.clone()).await;
    assert_eq!(first["params"]["notifications"], filter);
    let (mut none, _) = endpoint.listen(json!(43), json!({})).await;

    let changed = |kind: &str| format!("notifications/{kind}/list_changed");
    server.content().write("prompts/new.md", "New.");
    let notice = prompts.notice(&changed("prompts")).await;
    assert_eq!(notice["params"]["_meta"][META_SUBSCRIPTION], "listen-1");

    // Se a mudança dos prompts tivesse ido para o outro canal, viria antes.
    server.content().write("tools/other.yaml", TOOL);
    let notice = others.notice(&changed("tools")).await;
    assert_eq!(notice["params"]["_meta"][META_SUBSCRIPTION], 42);
    server.content().write("resources/new.txt", "New.");
    others.notice(&changed("resources")).await;
    prompts.assert_silent(Duration::from_millis(300)).await;
    none.assert_silent(Duration::ZERO).await;
}

/// RF-11, com nada do que é assinado em cache.
async fn change_right_after_the_acknowledgement_is_not_lost(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let filter = json!({"promptsListChanged": true, "resourceSubscriptions": [NOTE]});
    let (mut events, _) = server.mcp().listen(json!(1), filter).await;
    server.content().write("prompts/new.md", "New.");
    server.content().write("resources/note.txt", "Changed.");
    let mut found = Vec::new();
    for _ in 0..2 {
        let notice = events.message().await;
        found.push(notice["method"].as_str().unwrap().to_owned());
    }
    found.sort();
    let expected = [
        "notifications/prompts/list_changed",
        "notifications/resources/updated",
    ];
    assert_eq!(found, expected);
    let names = server.mcp().list("prompts").await;
    assert_eq!(names.len(), 2);
}

async fn subscription_follows_resources(mode: Mode) {
    let content = content().file("resources/other.txt", "Other.");
    let server = mode.fast(content).start().await;
    let endpoint = server.mcp();
    for name in ["note", "other"] {
        let uri = format!("wlm://resources/{name}.txt");
        let request = endpoint.call("resources/read", json!({"uri": uri}));
        request.send().await.result();
    }
    let filter = json!({"resourceSubscriptions": [NOTE]});
    let (mut events, first) = endpoint.listen(json!(5), filter.clone()).await;
    assert_eq!(first["params"]["notifications"], filter);

    server.content().write("resources/other.txt", "Changed.");
    events.assert_silent(Duration::from_millis(300)).await;
    server
        .content()
        .write("resources/note.txt", "Changed note.");
    let notice = events.notice("notifications/resources/updated").await;
    assert_eq!(notice["params"]["uri"], NOTE);
    assert_eq!(notice["params"]["_meta"][META_SUBSCRIPTION], 5);
    // O aviso só serve se a leitura seguinte já traz o conteúdo novo.
    let request = endpoint.call("resources/read", json!({"uri": NOTE}));
    let result = request.send().await.result();
    assert_eq!(result["contents"][0]["text"], "Changed note.");
}

async fn subscription_limits_the_uris(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    let uris = |count| -> Value {
        let uri = |index| json!(format!("wlm://resources/{index}.txt"));
        (0..count).map(uri).collect()
    };
    let filter = json!({"resourceSubscriptions": uris(256)});
    endpoint.listen(json!(1), filter).await;

    let filter = json!({"resourceSubscriptions": uris(257)});
    let request = endpoint.call("subscriptions/listen", json!({"notifications": filter}));
    assert_eq!(request.send().await.error()["code"], INVALID_PARAMS);
}

/// RF-11, última frase, e 001: os canais não atrasam o encerramento.
async fn subscription_ends_with_the_server(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    let filter = json!({"promptsListChanged": true});
    let (mut events, _) = endpoint.listen(json!("last"), filter).await;

    let started = Instant::now();
    let exit = server.stop().await;
    assert!(started.elapsed() < Duration::from_secs(3), "{exit:#?}");
    assert_eq!(exit.status.code(), Some(0), "{exit:#?}");
    let last = events.message().await;
    assert_eq!(last["id"], "last", "{last}");
    assert_eq!(last["result"]["resultType"], "complete", "{last}");
    assert_eq!(last["result"]["_meta"][META_SUBSCRIPTION], "last");
    events.assert_closed().await;
}
