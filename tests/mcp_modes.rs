//! Escolha do modo de operação e servidores do modo vários (003 RF-05 a RF-10 e
//! as rotas de 004).

#[macro_use]
mod common;

use common::{
    Builder, Content, Server, eventually,
    mcp::{Endpoint, Session, Sse, values},
};
use reqwest::Method;
use serde_json::{Value, json};

mcp_tests! {
    once: [
        root_items_choose_the_single_mode,
        folders_with_items_choose_the_multi_mode,
        anything_else_is_the_single_mode,
        broken_links_count_by_their_names,
        ambiguous_root_prevents_the_startup,
        folders_with_invalid_names_are_cited,
        configured_mode_wins,
        invalid_folder_names_are_ignored,
        folder_name_must_be_exact,
        folders_are_created_and_removed_without_a_restart,
        servers_do_not_share_content_or_sessions,
    ]
}

const PROMPT: &str = "Hello.";

async fn status(endpoint: &Endpoint) -> u16 {
    let request = endpoint.call("prompts/list", json!({}));
    request.send().await.status.as_u16()
}

/// Inicia e confere o modo: qual das rotas existe e o que foi para o log.
async fn assert_mode(builder: Builder, mode: &str, folder: &str) -> Server {
    let server = builder.start().await;
    let (single, multi) = match mode {
        "single" => (200, 404),
        _ => (404, 200),
    };
    assert_eq!(status(&server.folder("")).await, single, "/mcp");
    assert_eq!(status(&server.folder(folder)).await, multi, "/{folder}/mcp");
    // RF-08: o modo e o motivo, com o nome de campo que a spec não define.
    server
        .wait_log("modo escolhido", |event| {
            let mut fields = event.as_object().unwrap().values();
            event["event"] != "configuration" && fields.any(|value| value == mode)
        })
        .await;
    server
}

/// RF-07, item 1, inclusive com servidores nas subpastas.
async fn root_items_choose_the_single_mode() {
    for item in [
        "INSTRUCTIONS.md",
        "tools.json",
        "tools.yaml",
        "tools/echo.yaml",
        "skills/demo/SKILL.md",
        "prompts/hello.md",
        "resources/note.txt",
    ] {
        let content = Content::new()
            .file(item, "")
            .file("other/prompts/hello.md", PROMPT);
        assert_mode(Server::builder(content), "single", "other").await;
    }
}

/// RF-07, item 2.
async fn folders_with_items_choose_the_multi_mode() {
    for item in [
        "INSTRUCTIONS.md",
        "tools.json",
        "tools.yaml",
        "tools/echo.yaml",
        "skills/demo/SKILL.md",
        "prompts/hello.md",
        "resources/note.txt",
    ] {
        let content = Content::new()
            .file(&format!("demo/{item}"), "")
            .file("README.md", "Not a server.");
        assert_mode(Server::builder(content), "multi", "demo").await;
    }
}

/// RF-07, item 3.
async fn anything_else_is_the_single_mode() {
    for content in [
        Content::new(),
        Content::new().file("README.md", "x"),
        Content::new().file("docs/guide.md", "x"),
        // Dois níveis abaixo, oculto ou com outro tipo, não conta.
        Content::new().file("a/b/INSTRUCTIONS.md", "x"),
        Content::new().file(".git/INSTRUCTIONS.md", "x"),
        Content::new().file("docs/tools", "a file"),
    ] {
        assert_mode(Server::builder(content), "single", "docs").await;
    }
}

/// RF-04 e RF-07: o link quebrado conta como o arquivo que ele seria.
async fn broken_links_count_by_their_names() {
    let demo = || Content::new().file("demo/prompts/hello.md", PROMPT);
    let content = demo().link("tools.json", "absent");
    assert_mode(Server::builder(content), "single", "demo").await;

    let content = Content::new().link("server.yaml", "absent");
    let server = Server::builder(content).start().await;
    assert_eq!(status(&server.folder("")).await, 503);
}

/// RF-19 e decisão 0017: o token da raiz não protegeria as subpastas.
async fn ambiguous_root_prevents_the_startup() {
    let demo = || Content::new().file("demo/prompts/hello.md", PROMPT);
    for content in [
        demo().file("server.yaml", "token:\n  value: server-token-2\n"),
        demo().file("server.json", "{}"),
        demo().link("server.yaml", "absent"),
    ] {
        let exit = Server::builder(content).run_to_exit().await;
        assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
        let error = exit.event("startup_failed")["error"].as_str().unwrap();
        assert!(error.contains("WLM_MODE"), "{error}");
    }

    let root = "token:\n  value: server-token-2\n";
    let builder = Server::builder(demo().file("server.yaml", root));
    let server = assert_mode(builder.env("WLM_MODE", "multi"), "multi", "demo").await;
    let warning = server.wait_event("root_file_ignored").await;
    assert_eq!(
        (&warning["level"], &warning["file"]),
        (&json!("warn"), &json!("server.yaml"))
    );

    let builder = Server::builder(demo().file("server.yaml", root));
    let server = builder.env("WLM_MODE", "single").start().await;
    assert_eq!(status(&server.folder("")).await, 401);
    assert_eq!(status(&server.folder("demo")).await, 404);
}

/// RF-19.
async fn folders_with_invalid_names_are_cited() {
    let content = Content::new().file("my server/prompts/hello.md", PROMPT);
    let server = assert_mode(Server::builder(content), "single", "demo").await;
    let warning = server.wait_event("server_ignored").await;
    assert_eq!(warning["file"], "my server");
}

/// RF-05 e RF-06.
async fn configured_mode_wins() {
    let content = || {
        Content::new()
            .file("prompts/root.md", PROMPT)
            .file("demo/prompts/hello.md", PROMPT)
    };
    let builder = Server::builder(content()).env("WLM_MODE", "multi");
    let server = assert_mode(builder, "multi", "demo").await;
    let prompts = server.folder("demo").list("prompts").await;
    assert_eq!(values(&prompts, "name"), ["hello"]);

    let content = content().file("server.yaml", "name: root\n");
    let builder = Server::builder(content).env("WLM_MODE", "single");
    let server = assert_mode(builder, "single", "demo").await;
    let prompts = server.folder("").list("prompts").await;
    assert_eq!(values(&prompts, "name"), ["root"]);
}

/// RF-10.
async fn invalid_folder_names_are_ignored() {
    let long = "x".repeat(63);
    let longer = "x".repeat(64);
    let valid = ["demo", "Acme_2.0-beta", "9", &long];
    let invalid = [
        "mcp",
        "sse",
        "messages",
        "healthz",
        "metrics",
        "_private",
        "-dash",
        "with space",
        "ação",
        &longer,
    ];
    let mut content = Content::new();
    for name in valid.iter().chain(&invalid) {
        content = content.file(&format!("{name}/prompts/hello.md"), PROMPT);
    }
    let content = content.file(".hidden/prompts/hello.md", PROMPT);
    let server = Server::builder(content).env("WLM_MODE", "multi");
    let server = server.start().await;
    for name in valid {
        assert_eq!(status(&server.folder(name)).await, 200, "{name}");
    }
    for name in invalid
        .iter()
        .chain(&[".hidden", "absent", "demo%2f", "%2e%2e"])
    {
        assert_eq!(status(&server.folder(name)).await, 404, "{name}");
    }
    let health = common::client().get(server.url("/healthz")).send().await;
    assert_eq!(health.unwrap().text().await.unwrap(), "ok\n");
    for name in invalid {
        let warns = |event: &Value| {
            let mut fields = event.as_object().unwrap().values();
            event["level"] == "warn" && fields.any(|v| v.as_str().is_some_and(|v| v.contains(name)))
        };
        server.wait_log(name, warns).await;
    }
}

/// RF-06, também em volumes que não diferenciam maiúsculas: a resposta é a de uma
/// pasta que não existe, em todas as rotas, e antes de qualquer token.
async fn folder_name_must_be_exact() {
    let content = Content::new()
        .file("demo/server.yaml", "token:\n  value: server-token-2\n")
        .file("demo/prompts/hello.md", PROMPT);
    let server = Server::builder(content).env("WLM_MODE", "multi");
    let server = server.start().await;
    let absent = server
        .folder("absent")
        .initialize("2025-11-25")
        .send()
        .await;
    assert_eq!(absent.status, 404);
    for name in ["DEMO", "Demo", "demO"] {
        for endpoint in [
            server.folder(name),
            server.folder(name).token("server-token-2"),
        ] {
            assert_eq!(status(&endpoint).await, 404, "{name}");
            let reply = endpoint.initialize("2025-11-25").send().await;
            assert_eq!((reply.status, &reply.body), (absent.status, &absent.body));
            let reply = endpoint.http(Method::GET, "/sse").send().await;
            assert_eq!(reply.status, 404, "{name}");
        }
    }
    assert_eq!(status(&server.folder("demo")).await, 401);
    let demo = server.folder("demo").token("server-token-2");
    assert_eq!(status(&demo).await, 200);
}

/// RF-09.
async fn folders_are_created_and_removed_without_a_restart() {
    let content = Content::new().file("first/prompts/hello.md", PROMPT);
    let server = Server::builder(content)
        .env("WLM_REFRESH_INTERVAL", "100ms")
        .start()
        .await;
    let (first, second) = (server.folder("first"), server.folder("second"));
    assert_eq!(status(&first).await, 200);
    assert_eq!(status(&second).await, 404);

    server.content().write("second/prompts/new.md", PROMPT);
    eventually("a pasta nova não foi percebida", async || {
        (status(&second).await == 200).then_some(())
    })
    .await;
    assert_eq!(values(&second.list("prompts").await, "name"), ["new"]);
    let session = Session::open(&second, "2025-11-25").await;

    server.content().remove_folder("second");
    eventually("a pasta removida continuou no ar", async || {
        (status(&second).await == 404).then_some(())
    })
    .await;
    let reply = session.call("prompts/list", json!({})).send().await;
    assert_eq!(reply.status, 404);
    assert_eq!(status(&first).await, 200);
}

/// A sessão guarda o servidor em que foi criada (004 RF-17).
async fn servers_do_not_share_content_or_sessions() {
    let content = Content::new()
        .file("a/prompts/from-a.md", PROMPT)
        .file("a/server.yaml", "name: first\n")
        .file("b/prompts/from-b.md", PROMPT);
    let server = Server::builder(content).start().await;
    let (a, b) = (server.folder("a"), server.folder("b"));
    assert_eq!(values(&a.list("prompts").await, "name"), ["from-a"]);
    assert_eq!(values(&b.list("prompts").await, "name"), ["from-b"]);

    let session = Session::open(&a, "2025-11-25").await;
    assert_eq!(session.info["serverInfo"]["name"], "first");
    let mut foreign = session.clone();
    foreign.endpoint = b.clone();
    assert!(!foreign.is_alive().await);
    assert_eq!(foreign.get().send().await.status, 404);
    assert_eq!(foreign.delete().send().await.status, 404);
    assert!(session.is_alive().await);

    let ping = common::mcp::message(json!(1), "ping", json!({}));
    let (mut sse, _) = Sse::connect(&a).await;
    let messages = sse.messages.clone();
    sse.messages = messages.replacen("/a/", "/b/", 1);
    assert_eq!(sse.post(ping.clone()).send().await.status, 404);
    sse.messages = messages;
    assert_eq!(sse.post(ping).send().await.status, 202);
}
