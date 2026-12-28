//! Atualização, conteúdo inválido e liberação por ociosidade (005 RF-06, RF-08
//! a RF-17 e 003 RF-01), vistos por um cliente.

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::{
    Content, Mode, Server, eventually,
    mcp::{Client, Session, values},
};
use serde_json::{Value, json};
use tokio::time::sleep;

mcp_tests! {
    both_modes: [
        changes_appear_within_one_interval,
        created_and_removed_items_appear_and_disappear,
        watch_mode_sees_changes,
        off_mode_keeps_what_is_cached,
        off_mode_rereads_after_the_idle_time,
        uncached_files_are_always_read_again,
        broken_file_keeps_the_previous_version,
        broken_server_file_keeps_the_previous_version,
        broken_server_file_without_a_previous_version_is_unavailable,
        json_wins_even_when_broken,
        idle_server_notifies_when_it_resumes,
    ]
}

const NOTE: &str = "wlm://resources/note.txt";

fn content() -> Content {
    Content::new()
        .file("resources/note.txt", "one")
        .file("prompts/hello.md", "one")
}

fn client(server: &Server) -> Client {
    Client::Modern(server.mcp())
}

async fn note(server: &Server) -> String {
    client(server).text(NOTE).await.unwrap()
}

/// Texto do prompt `hello`, ou `None` se ele não existir.
async fn hello(server: &Server) -> Option<String> {
    let text = client(server).prompt("hello", json!({})).await.ok()?;
    Some(text.trim_end().to_owned())
}

/// Erros que citam `file`.
fn errors(logs: &[Value], file: &str) -> usize {
    let cites = |event: &&Value| event["level"] == "error" && event.to_string().contains(file);
    logs.iter().filter(cites).count()
}

async fn changes_appear_within_one_interval(mode: Mode) {
    const INTERVAL: Duration = Duration::from_millis(500);
    // Folga para uma máquina de testes ocupada.
    const SLACK: Duration = Duration::from_millis(1000);
    let builder = mode.builder(content());
    let server = builder.env("WLM_REFRESH_INTERVAL", "500ms").start().await;
    // Mesmo tamanho: resta a data para perceber a mudança.
    for text in ["one", "two", "six"] {
        server.content().write("resources/note.txt", text);
        server.content().write("prompts/hello.md", text);
        let changed = Instant::now();
        eventually("mudança invisível", async || {
            let current = note(&server).await == text;
            (current && hello(&server).await.as_deref() == Some(text)).then_some(())
        })
        .await;
        assert!(
            changed.elapsed() < INTERVAL + SLACK,
            "{:?}",
            changed.elapsed()
        );
    }
}

async fn created_and_removed_items_appear_and_disappear(mode: Mode) {
    // Nenhuma das pastas existe no início.
    let content = Content::new().file("INSTRUCTIONS.md", "one");
    let server = mode.fast(content).start().await;
    let endpoint = server.mcp();
    assert!(endpoint.list("prompts").await.is_empty());
    assert!(endpoint.list("resources").await.is_empty());

    server.content().write("prompts/new.md", "New.");
    server.content().write("resources/sub/new.txt", "New.");
    eventually("os itens não apareceram", async || {
        let prompts = endpoint.list("prompts").await;
        let resources = endpoint.list("resources").await;
        (prompts.len() == 1 && resources.len() == 1).then_some(())
    })
    .await;

    server.content().remove("prompts/new.md");
    server.content().remove_folder("resources");
    server.content().write("INSTRUCTIONS.md", "two");
    eventually("os itens não sumiram", async || {
        let prompts = endpoint.list("prompts").await;
        let resources = endpoint.list("resources").await;
        let info = endpoint.call("server/discover", json!({})).send().await;
        let updated = info.result()["instructions"]
            .as_str()
            .is_some_and(|text| text.trim_end() == "two");
        (prompts.is_empty() && resources.is_empty() && updated).then_some(())
    })
    .await;
    let mut client = client(&server);
    assert!(client.prompt("new", json!({})).await.is_err());
    assert!(client.text("wlm://resources/sub/new.txt").await.is_err());
}

/// RF-09. Onde não há aviso do sistema, vale a checagem periódica.
async fn watch_mode_sees_changes(mode: Mode) {
    let builder = mode.fast(content()).env("WLM_REFRESH_MODE", "watch");
    let server = builder.start().await;
    assert_eq!(note(&server).await, "one");
    server.content().write("resources/note.txt", "two");
    server
        .content()
        .write("prompts/folder-is-ignored/x.md", "x");
    server.content().write("prompts/new.md", "New.");
    eventually("mudança invisível", async || {
        let prompts = server.mcp().list("prompts").await;
        let listed = values(&prompts, "name") == ["hello", "new"];
        (listed && note(&server).await == "two").then_some(())
    })
    .await;
}

/// RF-10.
async fn off_mode_keeps_what_is_cached(mode: Mode) {
    let builder = mode.fast(content()).env("WLM_REFRESH_MODE", "off");
    let server = builder.start().await;
    assert_eq!(note(&server).await, "one");
    assert_eq!(hello(&server).await.as_deref(), Some("one"));
    server.content().write("resources/note.txt", "two");
    server.content().write("prompts/hello.md", "two");
    sleep(Duration::from_millis(400)).await;
    assert_eq!(note(&server).await, "one");
    assert_eq!(hello(&server).await.as_deref(), Some("one"));
}

/// RF-10 e RF-12: sem checagem, só a liberação da RAM explica a versão nova.
async fn off_mode_rereads_after_the_idle_time(mode: Mode) {
    let builder = mode.builder(content()).env("WLM_REFRESH_MODE", "off");
    let server = builder.env("WLM_IDLE_TIMEOUT", "1s").start().await;
    assert_eq!(note(&server).await, "one");
    server.content().write("resources/note.txt", "two");
    // Uma conexão aberta não é uso (RF-13).
    let filter = json!({"resourcesListChanged": true});
    let _channel = server.mcp().listen(json!(1), filter).await;
    assert_eq!(note(&server).await, "one");

    // Cada leitura é um uso e recomeça a contagem.
    let mut wait = Duration::from_millis(1500);
    let started = Instant::now();
    loop {
        sleep(wait).await;
        if note(&server).await == "two" {
            break;
        }
        assert!(
            started.elapsed() < common::LIMIT,
            "o cache não foi liberado"
        );
        wait *= 2;
    }
}

/// RF-06: acima de `WLM_CACHE_MAX_FILE`, nem o modo `off` guarda o arquivo.
async fn uncached_files_are_always_read_again(mode: Mode) {
    let content = Content::new().file("resources/note.txt", "1".repeat(5000));
    let builder = mode.builder(content).env("WLM_CACHE_MAX_FILE", "1KiB");
    let server = builder.env("WLM_REFRESH_MODE", "off").start().await;
    assert_eq!(note(&server).await, "1".repeat(5000));
    server
        .content()
        .write("resources/note.txt", "2".repeat(6000));
    assert_eq!(note(&server).await, "2".repeat(6000));
}

/// RF-15 e RF-16.
async fn broken_file_keeps_the_previous_version(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let endpoint = server.mcp();
    assert_eq!(hello(&server).await.as_deref(), Some("one"));

    let mut broken = 0;
    for text in ["{{undeclared}}", "---\narguments: [\n---\nx"] {
        server.content().write("prompts/hello.md", text);
        broken += 1;
        // O arquivo só é relido quando for pedido (RF-08).
        eventually("o erro não foi registrado", async || {
            assert_eq!(hello(&server).await.as_deref(), Some("one"));
            (errors(&server.logs(), "hello.md") == broken).then_some(())
        })
        .await;
        // Várias checagens e pedidos depois, ainda um só erro por versão.
        for _ in 0..6 {
            sleep(Duration::from_millis(60)).await;
            assert_eq!(hello(&server).await.as_deref(), Some("one"));
            assert_eq!(values(&endpoint.list("prompts").await, "name"), ["hello"]);
        }
        let logs = server.logs();
        assert_eq!(errors(&logs, "hello.md"), broken, "{logs:#?}");
    }

    server.content().write("prompts/hello.md", "two");
    eventually("a correção não apareceu", async || {
        (hello(&server).await.as_deref() == Some("two")).then_some(())
    })
    .await;
    let logs = server.logs();
    assert_eq!(errors(&logs, "hello.md"), broken, "{logs:#?}");
}

/// RF-16 para o arquivo que define o acesso: nem abre nem derruba o servidor.
async fn broken_server_file_keeps_the_previous_version(mode: Mode) {
    let content = content().file("server.yaml", "name: acme\ntoken:\n  value: secret-1\n");
    let server = mode.fast(content).start().await;
    let status = async |token: &str| {
        let endpoint = server.mcp().token(token);
        let request = endpoint.call("prompts/list", json!({}));
        request.send().await.status.as_u16()
    };
    assert_eq!(status("secret-1").await, 200);

    server.content().write("server.yaml", "token: [\n");
    eventually("o erro não foi registrado", async || {
        assert_eq!(status("secret-1").await, 200);
        assert_eq!(status("other").await, 401);
        (errors(&server.logs(), "server.yaml") > 0).then_some(())
    })
    .await;
    let request = server.mcp().call("prompts/list", json!({}));
    assert_eq!(request.send().await.status, 401);

    server
        .content()
        .write("server.yaml", "token:\n  value: secret-2\n");
    eventually("o token não mudou", async || {
        (status("secret-2").await == 200).then_some(())
    })
    .await;
    assert_eq!(status("secret-1").await, 401);
}

/// RF-17.
async fn broken_server_file_without_a_previous_version_is_unavailable(mode: Mode) {
    let content = content().file("server.yaml", "name: [\n");
    let server = mode.fast(content).start().await;
    let status = async || {
        let request = server.mcp().call("prompts/list", json!({}));
        request.send().await.status.as_u16()
    };
    for _ in 0..3 {
        assert_eq!(status().await, 503);
    }
    server
        .wait_log("server.yaml", |event| {
            errors(std::slice::from_ref(event), "server.yaml") > 0
        })
        .await;
    server.content().write("server.yaml", "name: acme\n");
    eventually("a correção não apareceu", async || {
        (status().await == 200).then_some(())
    })
    .await;
}

/// 003 RF-01.
async fn json_wins_even_when_broken(mode: Mode) {
    let tool = "description: Echo\ncommand: [\"echo\"]\n";
    let content = content()
        .file(
            "tools/both.json",
            "{\"description\": \"J\", \"command\": [\"echo\"]}",
        )
        .file("tools/both.yaml", tool)
        .file("tools/broken.json", "{")
        .file("tools/broken.yaml", tool)
        // RF-02.
        .file("tools/short.yml", tool)
        .file("tools/upper.YAML", tool)
        .file("tools/upper2.JSON", "{}");
    let server = mode.fast(content).start().await;
    let tools = server.mcp().list("tools").await;
    assert_eq!(values(&tools, "name"), ["both"]);
    assert_eq!(tools[0]["description"], "J");
    for file in ["both", "broken", "short.yml", "upper.YAML", "upper2.JSON"] {
        let warns = |event: &Value| event["level"] == "warn" && event.to_string().contains(file);
        server.wait_log(file, warns).await;
    }

    let content = Content::new()
        .file("server.yaml", "name: acme\n")
        .file("server.json", "{");
    let server = mode.builder(content).start().await;
    let request = server.mcp().call("prompts/list", json!({}));
    assert_eq!(request.send().await.status, 503);
}

/// RF-11 a RF-14: um canal aberto não mantém o monitoramento, e a mudança
/// perdida é avisada na requisição seguinte.
async fn idle_server_notifies_when_it_resumes(mode: Mode) {
    let builder = mode.fast(content()).env("WLM_IDLE_TIMEOUT", "500ms");
    let server = builder.start().await;
    let endpoint = server.mcp();
    let session = Session::open(&endpoint, "2025-11-25").await;
    for kind in ["prompts", "resources", "tools"] {
        endpoint.list(kind).await;
    }
    let mut old = session.get().events().await;
    let filter = json!({"promptsListChanged": true, "resourcesListChanged": true});
    let (mut new, _) = endpoint.listen(json!(1), filter).await;
    sleep(Duration::from_millis(1500)).await;

    server.content().write("prompts/new.md", "New.");
    new.assert_silent(Duration::from_millis(500)).await;
    old.assert_silent(Duration::ZERO).await;

    let prompts = endpoint.list("prompts").await;
    assert_eq!(values(&prompts, "name"), ["hello", "new"]);
    new.notice("notifications/prompts/list_changed").await;
    old.notice("notifications/prompts/list_changed").await;
    // O que não mudou não gera aviso, mesmo relido.
    endpoint.list("resources").await;
    endpoint.list("tools").await;
    new.assert_silent(Duration::from_millis(300)).await;
    old.assert_silent(Duration::ZERO).await;
}
