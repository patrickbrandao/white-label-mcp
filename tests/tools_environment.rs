//! Ambiente das tools: variáveis, tokens, pasta e entrada padrão (006 RF-10 a
//! RF-13). A leitura de `/proc` (RF-14) é testada na imagem.

#[macro_use]
mod common;

use common::{
    Builder, Content, FOLDER, Mode, Server, eventually,
    mcp::Client,
    tools::{self, refuse, succeed},
};
use serde_json::{Value, json};

mcp_tests! {
    ignore = "aguarda a tarefa 025";
    both_modes: [
        variables_are_only_those_declared,
        path_does_not_depend_on_the_server,
        global_token_is_never_exposed,
        server_token_is_never_exposed,
        tool_runs_at_the_server_root,
        input_is_empty,
        server_files_are_not_inherited,
    ]
    once: [
        tokens_of_other_servers_are_never_exposed,
        unreadable_neighbour_stops_only_tools_that_inherit,
    ]
}

/// Uma tool para cada forma de `env`. Todas mostram o ambiente inteiro.
const TOOLS: &str = "tools:
- {name: default, command: [env]}
- {name: none, command: [env], env: none}
- {name: all, command: [env], env: all}
- name: list
  command: [env]
  env: [VISIBLE, ABSENT, WLM_TOKEN, WLM_TOKEN_FILE, TOKEN_ACME, TOKEN_OTHER]
- {name: empty, command: [env], env: []}
";

/// As que herdam variáveis.
const INHERIT: [&str; 2] = ["all", "list"];

const GLOBAL: &str = "global-token-1";
const LOCAL: &str = "server-token-2";
const OTHER: &str = "other-token-3";

fn with_visible(builder: Builder) -> Builder {
    let builder = builder.env("VISIBLE", "a b=c;$(id)");
    builder.env("OTHER_VISIBLE", "yes")
}

fn variables(text: &str) -> Vec<&str> {
    text.lines().collect()
}

fn path(text: &str) -> &str {
    let mut lines = text.lines();
    let found = lines.find_map(|line| line.strip_prefix("PATH="));
    found.unwrap_or_else(|| panic!("sem PATH: {text}"))
}

fn assert_hidden(text: &str) {
    for secret in [
        GLOBAL,
        LOCAL,
        OTHER,
        "WLM_TOKEN",
        "TOKEN_ACME",
        "TOKEN_OTHER",
    ] {
        assert!(!text.contains(secret), "{secret} exposto: {text}");
    }
}

/// RF-11 e RF-12.
async fn variables_are_only_those_declared(mode: Mode) {
    let content = Content::new().file("tools.yaml", TOOLS);
    let server = with_visible(mode.builder(content)).start().await;
    let mut client = Client::Modern(server.mcp());
    for name in ["default", "none", "empty"] {
        let text = succeed(&mut client, name, json!({})).await;
        assert_eq!(variables(&text).len(), 1, "{name}: {text}");
        assert!(!path(&text).is_empty(), "{name}");
    }
    let text = succeed(&mut client, "list", json!({})).await;
    let lines = variables(&text);
    assert!(lines.contains(&"VISIBLE=a b=c;$(id)"), "{text}");
    assert_eq!(lines.len(), 2, "{text}");
    let text = succeed(&mut client, "all", json!({})).await;
    for expected in ["VISIBLE=a b=c;$(id)", "OTHER_VISIBLE=yes"] {
        assert!(variables(&text).contains(&expected), "{text}");
    }
    assert!(text.contains("WLM_ROOT="), "{text}");
}

/// RF-12: o `PATH` é fixo, seja qual for o do servidor.
async fn path_does_not_depend_on_the_server(mode: Mode) {
    let content = Content::new().file("tools.yaml", TOOLS);
    let builder = mode.builder(content).env("PATH", "/wlm-nonexistent");
    let server = builder.start().await;
    let mut client = Client::Modern(server.mcp());
    let expected = succeed(&mut client, "none", json!({})).await;
    let expected = path(&expected);
    assert!(!expected.contains("nonexistent"), "{expected}");
    for name in ["default", "all", "list"] {
        let text = succeed(&mut client, name, json!({})).await;
        assert_eq!(path(&text), expected, "{name}");
        let count = text.lines().filter(|it| it.starts_with("PATH=")).count();
        assert_eq!(count, 1, "{name}: {text}");
    }
}

/// RF-13.
async fn global_token_is_never_exposed(mode: Mode) {
    let secret = Content::new().file("token", GLOBAL);
    let file = secret.path().join("token");
    for (name, value) in [
        ("WLM_TOKEN", GLOBAL),
        ("WLM_TOKEN_FILE", file.to_str().unwrap()),
    ] {
        let content = Content::new().file("tools.yaml", TOOLS);
        let builder = with_visible(mode.builder(content)).env(name, value);
        let server = builder.start().await;
        let mut client = Client::Modern(server.mcp().token(GLOBAL));
        for tool in INHERIT {
            let text = succeed(&mut client, tool, json!({})).await;
            assert!(text.contains("VISIBLE="), "{text}");
            assert_hidden(&text);
            assert!(!text.contains(file.to_str().unwrap()), "{text}");
        }
    }
}

/// RF-13, com o token global e sem ele.
async fn server_token_is_never_exposed(mode: Mode) {
    for global in [false, true] {
        let content = Content::new()
            .file("tools.yaml", TOOLS)
            .file("server.yaml", "token:\n  env: TOKEN_ACME\n");
        let builder = with_visible(mode.builder(content)).env("TOKEN_ACME", LOCAL);
        let builder = if global {
            builder.env("WLM_TOKEN", GLOBAL)
        } else {
            builder
        };
        let server = builder.start().await;
        let mut client = Client::Modern(server.mcp().token(LOCAL));
        for tool in INHERIT {
            let text = succeed(&mut client, tool, json!({})).await;
            assert!(text.contains("VISIBLE="), "{text}");
            assert_hidden(&text);
        }
    }
}

/// Dois servidores MCP: o dos testes e outro, com `server_file`.
fn neighbours(server_file: &str) -> Builder {
    let content = Content::new()
        .file(&format!("{FOLDER}/tools.yaml"), TOOLS)
        .file("other/server.yaml", server_file);
    let builder = Server::builder(content)
        .env("WLM_MODE", "multi")
        .env("WLM_REFRESH_INTERVAL", "100ms");
    with_visible(builder).env("TOKEN_OTHER", OTHER)
}

/// RF-13: mesmo que ninguém tenha usado o outro servidor.
async fn tokens_of_other_servers_are_never_exposed() {
    let server = neighbours("token:\n  env: TOKEN_OTHER\n").start().await;
    let mut client = Client::Modern(server.folder(FOLDER));
    for tool in INHERIT {
        let text = succeed(&mut client, tool, json!({})).await;
        assert!(text.contains("VISIBLE="), "{text}");
        assert_hidden(&text);
    }

    // Um servidor MCP criado depois também conta.
    let server = neighbours("name: other\n").env("TOKEN_NEW", "new-token-4");
    let server = server.start().await;
    let mut client = Client::Modern(server.folder(FOLDER));
    let text = succeed(&mut client, "all", json!({})).await;
    assert!(text.contains("TOKEN_NEW"), "{text}");
    let file = "token:\n  env: TOKEN_NEW\n";
    server.content().write("new/server.yaml", file);
    eventually("o token novo continua exposto", async || {
        let text = succeed(&mut client, "all", json!({})).await;
        (!text.contains("new-token-4") && !text.contains("TOKEN_NEW")).then_some(())
    })
    .await;
}

/// RF-13: sem saber que variável guarda o token do vizinho, nada é herdado.
async fn unreadable_neighbour_stops_only_tools_that_inherit() {
    let server = neighbours("token:\n  env: TOKEN_OTHER\n  other: [\n")
        .start()
        .await;
    let mut client = Client::Modern(server.folder(FOLDER));
    for tool in INHERIT {
        let text = refuse(&mut client, tool, json!({})).await;
        assert_hidden(&text);
        assert!(!text.contains("VISIBLE="), "{text}");
    }
    for tool in ["default", "none"] {
        succeed(&mut client, tool, json!({})).await;
    }

    let file = "token:\n  env: TOKEN_OTHER\n";
    server.content().write("other/server.yaml", file);
    let text = eventually("a correção não apareceu", async || {
        let result = client.call_tool("all", json!({})).await.ok()?;
        let (text, is_error) = tools::output(&result);
        (!is_error).then(|| text.to_owned())
    })
    .await;
    assert!(text.contains("VISIBLE="), "{text}");
    assert_hidden(&text);
}

/// RF-10.
async fn tool_runs_at_the_server_root(mode: Mode) {
    let content = tools::content().file("tools/pwd.yaml", "command: [pwd]\n");
    let server = mode.builder(content).start().await;
    let mut client = Client::Modern(server.mcp());
    let root = server.content().path().canonicalize().unwrap();
    let root = match mode {
        Mode::Single => root,
        Mode::Multi => root.join(FOLDER),
    };
    let text = succeed(&mut client, "pwd", json!({})).await;
    assert_eq!(text, format!("{}\n", root.display()));
    let script = json!({"script": "ls tools"});
    let text = succeed(&mut client, "sh", script).await;
    assert_eq!(text, "pwd.yaml\nsh.json\n");
}

async fn run(server: &Server, script: &str) -> String {
    let arguments: Value = json!({"script": script});
    succeed(&mut Client::Modern(server.mcp()), "sh", arguments).await
}

/// RF-10: a leitura termina na hora, em vez de esperar.
async fn input_is_empty(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    let text = run(
        &server,
        "if read -r line; then echo read; else echo end; fi",
    )
    .await;
    assert_eq!(text, "end\n");
}

/// Conexões e arquivos do servidor, que dariam à tool acesso a outros clientes.
async fn server_files_are_not_inherited(mode: Mode) {
    let script = "i=3; while [ $i -lt 100 ]; do \
        if [ -e /dev/fd/$i ]; then echo $i; fi; i=$((i + 1)); done; echo end";
    // No macOS, um servidor pode herdar um arquivo de outro teste, aberto no
    // instante em que é criado. O que é do próprio servidor aparece sempre.
    let mut found = String::new();
    for _ in 0..5 {
        let server = mode.builder(tools::content()).start().await;
        found = run(&server, script).await;
        if found == "end\n" {
            return;
        }
    }
    panic!("arquivos herdados: {found}");
}
