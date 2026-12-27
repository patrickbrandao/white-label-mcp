//! Variáveis com o token de um servidor MCP que mudou, sumiu ou acabou de ser
//! criado (006 RF-13), e `arguments: null` (006 RF-07).
//! verify: content cache tools protocol transport

#[macro_use]
mod common;

use std::time::Duration;

use common::{
    Builder, Content, FOLDER, Mode, Server, eventually,
    mcp::{Client, INVALID_PARAMS},
    tools::{refuse, succeed},
};
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        null_arguments_are_a_protocol_error,
        own_variable_stays_hidden_without_the_file,
    ]
    once: [
        removed_file_of_an_unused_server_keeps_its_variable_hidden,
        removed_folder_keeps_its_variable_hidden,
        replaced_variable_stays_hidden,
        new_server_is_read_before_the_next_tool,
        hidden_variables_survive_the_idle_release,
        unreadable_file_still_stops_tools_that_inherit,
    ]
}

const TOOLS: &str = "tools:
- {name: all, command: [env], env: all}
- {name: list, command: [env], env: [VISIBLE, TOKEN_ONE, TOKEN_TWO]}
- {name: none, command: [env]}
";

/// As que herdam variáveis.
const INHERIT: [&str; 2] = ["all", "list"];

const CITES_ONE: &str = "token: {env: TOKEN_ONE}\n";
const CITES_TWO: &str = "token: {env: TOKEN_TWO}\n";

fn with_tokens(builder: Builder) -> Builder {
    builder
        .env("VISIBLE", "yes")
        .env("TOKEN_ONE", "invented-token-1")
        .env("TOKEN_TWO", "invented-token-2")
}

/// O servidor MCP das tools e outro, com o arquivo dado, que ninguém acessa.
fn neighbours(file: &str) -> Builder {
    let content = Content::new()
        .file(&format!("{FOLDER}/tools.yaml"), TOOLS)
        .file("other/server.json", file);
    with_tokens(Server::builder(content).env("WLM_MODE", "multi"))
}

/// Confere as duas formas de herdar.
async fn assert_hidden(client: &mut Client, hidden: &[&str]) {
    for tool in INHERIT {
        let text = succeed(client, tool, json!({})).await;
        assert!(text.contains("VISIBLE=yes"), "{tool}: {text}");
        for name in hidden {
            assert!(!text.contains(name), "{tool}: {name} exposta: {text}");
        }
    }
}

fn json_citing(variable: &str) -> String {
    json!({"token": {"env": variable}}).to_string()
}

async fn removed_file_of_an_unused_server_keeps_its_variable_hidden() {
    let server = neighbours(&json_citing("TOKEN_ONE")).start().await;
    server.content().remove("other/server.json");
    let mut client = Client::Modern(server.folder(FOLDER));
    assert_hidden(&mut client, &["TOKEN_ONE", "invented-token-1"]).await;
}

async fn removed_folder_keeps_its_variable_hidden() {
    let server = neighbours(&json_citing("TOKEN_ONE")).start().await;
    server.content().remove_folder("other");
    let mut client = Client::Modern(server.folder(FOLDER));
    assert_hidden(&mut client, &["TOKEN_ONE", "invented-token-1"]).await;
}

async fn replaced_variable_stays_hidden() {
    let server = neighbours(&json_citing("TOKEN_ONE")).start().await;
    let file = json_citing("TOKEN_TWO");
    server.content().write("other/server.json", file);
    let mut client = Client::Modern(server.folder(FOLDER));
    let both = ["TOKEN_ONE", "TOKEN_TWO"];
    assert_hidden(&mut client, &both).await;
    // Nem quando o servidor deixa de ter um token.
    server.content().write("other/server.json", "{}");
    assert_hidden(&mut client, &both).await;
}

/// Sem prazo para a mudança ser notada: vale para a primeira tool seguinte.
async fn new_server_is_read_before_the_next_tool() {
    let server = neighbours("{}").start().await;
    let mut client = Client::Modern(server.folder(FOLDER));
    let text = succeed(&mut client, "all", json!({})).await;
    assert!(text.contains("TOKEN_ONE"), "{text}");
    server.content().write("new/server.yaml", CITES_ONE);
    assert_hidden(&mut client, &["TOKEN_ONE"]).await;
    server.content().write("newer/server.yaml", CITES_TWO);
    assert_hidden(&mut client, &["TOKEN_ONE", "TOKEN_TWO"]).await;
}

async fn hidden_variables_survive_the_idle_release() {
    let builder = neighbours(&json_citing("TOKEN_ONE")).env("WLM_IDLE_TIMEOUT", "1s");
    let server = builder.start().await;
    let mut client = Client::Modern(server.folder(FOLDER));
    assert_hidden(&mut client, &["TOKEN_ONE"]).await;
    server.content().remove("other/server.json");
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_hidden(&mut client, &["TOKEN_ONE"]).await;
}

async fn unreadable_file_still_stops_tools_that_inherit() {
    let server = neighbours(&json_citing("TOKEN_ONE")).start().await;
    server.content().write("other/server.json", "{\"token\": [");
    let mut client = Client::Modern(server.folder(FOLDER));
    for tool in INHERIT {
        let text = refuse(&mut client, tool, json!({})).await;
        assert!(!text.contains("VISIBLE"), "{text}");
    }
    succeed(&mut client, "none", json!({})).await;
}

/// O próprio servidor MCP, cujo arquivo some antes do primeiro acesso.
async fn own_variable_stays_hidden_without_the_file(mode: Mode) {
    let content = Content::new()
        .file("tools.yaml", TOOLS)
        .file("server.yaml", CITES_ONE);
    let server = with_tokens(mode.builder(content)).start().await;
    server.content().remove("server.yaml");
    let endpoint = server.mcp();
    eventually("o servidor não ficou no ar", async || {
        let reply = endpoint.call("tools/list", json!({})).send().await;
        (reply.status == 200).then_some(())
    })
    .await;
    assert_hidden(&mut Client::Modern(endpoint), &["TOKEN_ONE"]).await;
}

/// RF-07, em todas as versões e transportes. O campo ausente é um objeto vazio.
async fn null_arguments_are_a_protocol_error(mode: Mode) {
    let content = Content::new().file("tools.yaml", TOOLS);
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let version = client.version();
        let result = client.call_tool("none", Value::Null).await;
        let error = result.expect_err(version);
        assert_eq!(error["code"], INVALID_PARAMS, "{version}: {error}");
        let request = client.request("tools/call", json!({"name": "none"}));
        assert!(request.await.unwrap()["content"].is_array(), "{version}");
    }
}
