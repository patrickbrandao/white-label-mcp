//! Token global e do servidor (008 RF-01 a RF-09). A comparação em tempo
//! constante é testada na unidade.

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::{
    Builder, Content, Mode, eventually,
    mcp::{Client, Endpoint, Session, Sse, message},
    tools::succeed,
};
use reqwest::Method;
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        no_token_opens_the_server_with_a_warning,
        global_token_alone,
        server_token_alone,
        either_token_is_enough,
        every_form_of_server_token_works,
        token_protects_every_route,
        only_the_header_carries_the_token,
        missing_secret_makes_the_server_unavailable,
        invalid_token_declaration_makes_the_server_unavailable,
        misplaced_token_never_goes_to_the_log,
        removed_file_does_not_open_a_server_never_used,
        broken_link_does_not_open_the_server,
        lost_link_target_does_not_open_the_server,
        empty_server_file_does_not_open_the_server,
    ]
    once: [
        tokens_belong_to_one_server,
        removed_file_does_not_open_a_new_server,
    ]
}

const GLOBAL: &str = "global-token-1";
const LOCAL: &str = "server-token-2";
const WRONG: &str = "wrong-token-33";

fn content(server_file: &str) -> Content {
    let content = Content::new().file("prompts/hello.md", "Hello.");
    if server_file.is_empty() {
        return content;
    }
    content.file("server.yaml", server_file)
}

fn local(mode: Mode) -> Builder {
    mode.builder(content(&format!("token:\n  value: {LOCAL}\n")))
}

async fn status(endpoint: &Endpoint) -> u16 {
    let request = endpoint.call("prompts/list", json!({}));
    request.send().await.status.as_u16()
}

/// Confere sem token, com o global, com o do servidor e com um errado.
async fn assert_access(builder: Builder, expected: [u16; 4]) {
    let server = builder.start().await;
    let endpoint = server.mcp();
    let found = [
        status(&endpoint).await,
        status(&endpoint.token(GLOBAL)).await,
        status(&endpoint.token(LOCAL)).await,
        status(&endpoint.token(WRONG)).await,
    ];
    assert_eq!(found, expected, "ausente, global, do servidor, errado");
    let logs = format!("{:?}", server.stop().await);
    for token in [GLOBAL, LOCAL, WRONG] {
        assert!(!logs.contains(token), "{logs}");
    }
}

/// 003 RF-20: quem criou o arquivo pode ter deixado o token para depois.
async fn empty_server_file_does_not_open_the_server(mode: Mode) {
    for (file, text) in [
        ("server.yaml", ""),
        ("server.yaml", "# depois\n"),
        ("server.json", ""),
    ] {
        let server = mode.builder(content("").file(file, text)).start().await;
        assert_eq!(status(&server.mcp()).await, 503, "{file} {text:?}");
        assert_eq!(server.wait_event("content_invalid").await["file"], file);
    }
}

/// RF-04, primeira linha da tabela.
async fn no_token_opens_the_server_with_a_warning(mode: Mode) {
    assert_access(mode.builder(content("")), [200; 4]).await;

    let open = mode.builder(content("")).start().await;
    let before = open.logs();
    assert_eq!(status(&open.mcp()).await, 200);
    let warns = |event: &Value| event["level"] == "warn" && event.to_string().contains("token");
    // Só quando o servidor MCP é carregado.
    assert!(!before.iter().any(warns), "{before:#?}");
    open.wait_log("aviso de acesso aberto", warns).await;

    let closed = mode.builder(content("")).env("WLM_TOKEN", GLOBAL);
    let closed = closed.start().await;
    assert_eq!(status(&closed.mcp().token(GLOBAL)).await, 200);
    let logs = closed.stop().await.logs;
    assert!(!logs.iter().any(warns), "{logs:#?}");
}

async fn global_token_alone(mode: Mode) {
    let expected = [401, 200, 401, 401];
    let builder = mode.builder(content("")).env("WLM_TOKEN", GLOBAL);
    assert_access(builder, expected).await;

    let secret = Content::new().file("token", format!(" {GLOBAL}\n"));
    let path = secret.path().join("token");
    let builder = mode.builder(content(""));
    let builder = builder.env("WLM_TOKEN_FILE", path.to_str().unwrap());
    assert_access(builder, expected).await;
}

async fn server_token_alone(mode: Mode) {
    assert_access(local(mode), [401, 401, 200, 401]).await;
}

async fn either_token_is_enough(mode: Mode) {
    let builder = local(mode).env("WLM_TOKEN", GLOBAL);
    assert_access(builder, [401, 200, 200, 401]).await;
}

/// RF-03 e RF-08.
async fn every_form_of_server_token_works(mode: Mode) {
    let expected = [401, 401, 200, 401];
    let secret = Content::new().file("token", format!("{LOCAL}\n"));
    let path = secret.path().join("token");
    let file = format!("token:\n  file: {}\n", path.display());
    assert_access(mode.builder(content(&file)), expected).await;

    let env = "token:\n  env: TOKEN_ACME\n";
    let builder = mode.builder(content(env)).env("TOKEN_ACME", LOCAL);
    assert_access(builder, expected).await;

    let server = local(mode).start().await;
    assert_eq!(status(&server.mcp().token(LOCAL)).await, 200);
    let warns = |event: &Value| event["level"] == "warn" && event.to_string().contains("value");
    server.wait_log("aviso de token em `value`", warns).await;
}

/// RF-06 e RF-09.
async fn token_protects_every_route(mode: Mode) {
    let server = local(mode).env("WLM_TOKEN", GLOBAL).start().await;
    let open = server.mcp();
    let endpoint = open.token(LOCAL);
    let session = Session::open(&endpoint, "2025-11-25").await;
    let (sse, _) = Sse::connect(&endpoint).await;
    let ping = message(json!(1), "ping", json!({}));
    let mut bodies = Vec::new();
    for header in [None, Some(format!("Bearer {WRONG}"))] {
        for request in [
            open.call("server/discover", json!({})),
            open.initialize("2025-11-25"),
            session.post(ping.clone()),
            session.get(),
            session.delete(),
            sse.post(ping.clone()),
            open.http(Method::GET, "/sse"),
        ] {
            // As requisições da sessão já trazem o token certo.
            let request = request.header("authorization", "");
            let request = match &header {
                Some(value) => request.header("authorization", value),
                None => request.without("authorization"),
            };
            let reply = request.send().await;
            assert_eq!(reply.status, 401, "{reply:#?}");
            let challenge = reply.header("www-authenticate").unwrap();
            assert!(challenge.starts_with("Bearer"), "{challenge}");
            bodies.push(reply.body);
        }
    }
    // Nada na resposta distingue os casos.
    bodies.dedup();
    assert_eq!(bodies.len(), 1, "{bodies:#?}");
    assert!(session.is_alive().await);

    let health = common::client().get(server.url("/healthz")).send().await;
    assert_eq!(health.unwrap().status(), 200);
}

/// RF-01.
async fn only_the_header_carries_the_token(mode: Mode) {
    let server = mode.builder(content("")).env("WLM_TOKEN", GLOBAL);
    let server = server.start().await;
    let endpoint = server.mcp();
    for query in ["token", "access_token", "authorization"] {
        let path = format!("/sse?{query}={GLOBAL}");
        let reply = endpoint.http(Method::GET, &path).send().await;
        assert_eq!(reply.status, 401, "{query}");
    }
    for (value, expected) in [
        (format!("Bearer {GLOBAL}"), 200),
        // O nome do esquema não diferencia maiúsculas (RFC 9110).
        (format!("bearer {GLOBAL}"), 200),
        (GLOBAL.to_owned(), 401),
        (format!("Basic {GLOBAL}"), 401),
        ("Bearer".to_owned(), 401),
        ("Bearer ".to_owned(), 401),
        (format!("Bearer {}", &GLOBAL[1..]), 401),
        (format!("Bearer {GLOBAL}x"), 401),
        (format!("Bearer {}", GLOBAL.to_uppercase()), 401),
    ] {
        let found = status(&endpoint.with("authorization", &value)).await;
        assert_eq!(found, expected, "{value:?}");
    }
}

/// RF-05: nem com o token global certo, pois o servidor está mal configurado.
async fn missing_secret_makes_the_server_unavailable(mode: Mode) {
    let secrets = Content::new().file("empty", "\n");
    let file = |name: &str| {
        let path = secrets.path().join(name);
        format!("token:\n  file: {}\n", path.display())
    };
    for (server_file, variable) in [
        (file("absent"), None),
        (file("empty"), None),
        ("token:\n  env: TOKEN_ACME\n".to_owned(), None),
        ("token:\n  env: TOKEN_ACME\n".to_owned(), Some("")),
    ] {
        for global in [false, true] {
            let mut builder = mode.builder(content(&server_file));
            if let Some(value) = variable {
                builder = builder.env("TOKEN_ACME", value);
            }
            if global {
                builder = builder.env("WLM_TOKEN", GLOBAL);
            }
            let server = builder.start().await;
            let endpoint = server.mcp();
            let tokens = [endpoint.token(GLOBAL), endpoint.token(LOCAL)];
            for endpoint in tokens.iter().chain([&endpoint]) {
                assert_eq!(status(endpoint).await, 503, "{server_file}");
            }
            let reply = endpoint.token(GLOBAL).initialize("2025-11-25").send().await;
            assert_eq!(reply.status, 503, "{server_file}");
            let reply = endpoint
                .token(GLOBAL)
                .http(Method::GET, "/sse")
                .send()
                .await;
            assert_eq!(reply.status, 503, "{server_file}");
            let errors = |event: &Value| event["level"] == "error";
            server.wait_log("erro do segredo", errors).await;
        }
    }
}

/// 003, `server.yaml`: mais de uma forma torna o arquivo inválido.
async fn invalid_token_declaration_makes_the_server_unavailable(mode: Mode) {
    for server_file in [
        format!("token:\n  value: {LOCAL}\n  env: TOKEN_ACME\n"),
        "token:\n  value: \"\"\n".to_owned(),
        "token:\n  vault: x\n".to_owned(),
        "token: {}\n".to_owned(),
        "token: [\n".to_owned(),
    ] {
        let builder = mode.builder(content(&server_file));
        let server = builder.env("TOKEN_ACME", LOCAL).start().await;
        for endpoint in [server.mcp(), server.mcp().token(LOCAL)] {
            assert_eq!(status(&endpoint).await, 503, "{server_file}");
        }
    }
}

/// 003 RF-18: em `server.json/yaml`, um token no lugar errado não vai para o log,
/// nem em `debug`.
async fn misplaced_token_never_goes_to_the_log(mode: Mode) {
    for (file, text) in [
        ("server.yaml", format!("name: a\n{LOCAL}: x\n")),
        ("server.yaml", format!("{LOCAL}: 1\n{LOCAL}: 2\n")),
        (
            "server.yaml",
            format!("token: {{{LOCAL}: 1, {LOCAL}: 2}}\n"),
        ),
        ("server.yaml", format!("limits: {{{LOCAL}: 1}}\n")),
        ("server.yaml", format!("limits: {{toolTimeout: {LOCAL}}}\n")),
        ("server.yaml", format!("token: {{value: '{LOCAL}\n")),
        ("server.yaml", format!("{LOCAL}: [\n")),
        ("server.json", format!(r#"{{"name": "a", "{LOCAL}": 1}}"#)),
        ("server.json", format!(r#"{{"{LOCAL}": 1, "{LOCAL}": 2}}"#)),
        ("server.json", format!(r#"{{"limits": {{"{LOCAL}": 1}}}}"#)),
        (
            "server.json",
            format!(r#"{{"limits": {{"toolMaxOutput": "{LOCAL}"}}}}"#),
        ),
        ("server.json", format!(r#"{{"token": {LOCAL}}}"#)),
        ("server.json", format!(r#"{{"token": {{"value": "{LOCAL}""#)),
    ] {
        let builder = mode.builder(content("").file(file, &text));
        let server = builder.env("WLM_LOG_LEVEL", "debug").start().await;
        assert_eq!(status(&server.mcp()).await, 503, "{text}");
        let is_error = |event: &Value| event["level"] == "error" && event["file"] == file;
        server.wait_log("erro do arquivo", is_error).await;
        let exit = server.stop().await;
        assert!(!format!("{exit:?}").contains(LOCAL), "{text}: {exit:#?}");
    }
}

/// No modo vários, um servidor protegido não afeta nem libera o vizinho.
async fn tokens_belong_to_one_server() {
    let content = Content::new()
        .file("a/server.yaml", format!("token:\n  value: {LOCAL}\n"))
        .file("b/server.yaml", format!("token:\n  value: {WRONG}\n"))
        .file("broken/server.yaml", "token: [\n")
        .file("open/prompts/hello.md", "Hello.");
    let server = common::Server::builder(content).env("WLM_MODE", "multi");
    let server = server.start().await;
    for (folder, expected) in [
        ("a", [401, 200, 401]),
        ("b", [401, 401, 200]),
        ("broken", [503, 503, 503]),
        ("open", [200, 200, 200]),
    ] {
        let endpoint = server.folder(folder);
        let found = [
            status(&endpoint).await,
            status(&endpoint.token(LOCAL)).await,
            status(&endpoint.token(WRONG)).await,
        ];
        assert_eq!(found, expected, "{folder}");
    }
}

/// O arquivo acabou de sumir: indisponível por 5 s, e depois aberto (005 RF-17).
async fn assert_opens_only_in_the_end(endpoint: &Endpoint) {
    let removed = Instant::now();
    eventually("o acesso não abriu", async || {
        let found = status(endpoint).await;
        if found == 200 {
            return Some(());
        }
        assert_eq!(found, 503);
        None
    })
    .await;
    assert!(removed.elapsed() > Duration::from_secs(4));
}

/// 005 RF-17: a leitura inicial basta para saber que havia um token.
async fn removed_file_does_not_open_a_server_never_used(mode: Mode) {
    let secret = Content::new().file("token", LOCAL);
    let path = secret.path().join("token");
    let check = async |file: String| {
        let builder = mode.builder(content(&file)).env("TOKEN_ACME", LOCAL);
        let server = builder.start().await;
        server.content().remove("server.yaml");
        assert_opens_only_in_the_end(&server.mcp()).await;
    };
    tokio::join!(
        check(format!("token:\n  value: {LOCAL}\n")),
        check(format!("token:\n  file: {}\n", path.display())),
        check("token:\n  env: TOKEN_ACME\n".to_owned()),
    );
    // Sem token, nada espera.
    let server = mode.builder(content("name: acme\n")).start().await;
    server.content().remove("server.yaml");
    assert_eq!(status(&server.mcp()).await, 200);
}

const NO_TARGET: &str = "the link target does not exist";

/// Erros de link quebrado em `file`.
fn broken_links(logs: &[Value], file: &str) -> usize {
    let is_broken = |event: &&Value| {
        event["level"] == "error" && event["file"] == file && event["reason"] == NO_TARGET
    };
    logs.iter().filter(is_broken).count()
}

/// 003 RF-04: um link sem destino é um arquivo inválido, e não um ausente.
async fn broken_link_does_not_open_the_server(mode: Mode) {
    for (file, neighbor) in [
        ("server.yaml", None),
        ("server.json", None),
        ("server.json", Some("server.yaml")),
    ] {
        let mut content = content("").link(file, "..data/server.yaml");
        if let Some(neighbor) = neighbor {
            content = content.file(neighbor, "name: open\n");
        }
        let server = mode.fast(content).start().await;
        let endpoint = server.mcp();
        for endpoint in [&endpoint, &endpoint.token(LOCAL), &endpoint] {
            assert_eq!(status(endpoint).await, 503, "{file}, {neighbor:?}");
        }
        // JSON também é YAML.
        let text = format!(r#"{{"token": {{"value": "{LOCAL}"}}}}"#);
        server.content().write("..data/server.yaml", text);
        eventually("a correção não apareceu", async || {
            match status(&endpoint).await {
                401 => Some(()),
                found => {
                    assert_eq!(found, 503, "{file}, {neighbor:?}");
                    None
                }
            }
        })
        .await;
        assert_eq!(status(&endpoint.token(LOCAL)).await, 200);
        let logs = server.stop().await.logs;
        assert_eq!(broken_links(&logs, file), 1, "{logs:#?}");
    }
}

/// 005 RF-16: com o servidor em uso, vale a versão anterior.
async fn lost_link_target_does_not_open_the_server(mode: Mode) {
    let content = content("")
        .file("..data/server.yaml", format!("token:\n  value: {LOCAL}\n"))
        .link("server.yaml", "..data/server.yaml");
    let server = mode.fast(content).start().await;
    let endpoint = server.mcp();
    let is_protected = async || {
        assert_eq!(status(&endpoint).await, 401);
        assert_eq!(status(&endpoint.token(LOCAL)).await, 200);
    };
    is_protected().await;
    server.content().remove("..data/server.yaml");
    eventually("o erro não foi registrado", async || {
        is_protected().await;
        (broken_links(&server.logs(), "server.yaml") > 0).then_some(())
    })
    .await;
    is_protected().await;
    server
        .content()
        .write("..data/server.yaml", format!("token:\n  value: {WRONG}\n"));
    eventually("o token novo não vale", async || {
        assert_eq!(status(&endpoint).await, 401);
        (status(&endpoint.token(WRONG)).await == 200).then_some(())
    })
    .await;
    let logs = server.stop().await.logs;
    assert_eq!(broken_links(&logs, "server.yaml"), 1, "{logs:#?}");
}

/// O mesmo para uma pasta criada com o processo no ar, lida para uma tool de
/// outro servidor que herda variáveis.
async fn removed_file_does_not_open_a_new_server() {
    let tools = "tools:\n- {name: all, command: [env], env: all}\n";
    let content = Content::new().file("a/tools.yaml", tools);
    let server = common::Server::builder(content).env("WLM_MODE", "multi");
    let server = server.start().await;
    let files = server.content();
    files.write("new/server.yaml", format!("token:\n  value: {LOCAL}\n"));
    files.write("open/prompts/hello.md", "Hello.");
    let mut client = Client::Modern(server.folder("a"));
    succeed(&mut client, "all", json!({})).await;
    files.remove("new/server.yaml");
    assert_eq!(status(&server.folder("open")).await, 200);
    assert_opens_only_in_the_end(&server.folder("new")).await;
}
