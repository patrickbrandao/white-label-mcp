//! Canais de eventos abertos com um token que deixou de valer (008 RF-21), nos
//! três transportes. Nos testes, só o servidor age depois da mudança: nenhuma
//! requisição o ajuda a percebê-la.
//!
//! verify: access cache config content protocol transport

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::{
    Content, Mode, Server, eventually,
    mcp::{Endpoint, Events, Session, Sse},
};
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        changed_token_closes_every_channel,
        changed_token_file_closes_every_channel,
        channel_of_an_open_server_closes_when_it_asks_for_a_token,
        channel_continues_when_the_server_becomes_open,
        only_the_global_token_survives_the_removal_of_the_other,
        broken_server_file_keeps_the_channels,
        removed_server_file_closes_the_channels_when_it_is_confirmed,
    ]
    once: [other_servers_keep_their_channels]
}

const GLOBAL: &str = "global-token-1";
const OLD: &str = "server-token-2";
const NEW: &str = "server-token-3";

fn token(value: &str) -> String {
    format!("token:\n  value: {value}\n")
}

fn content(server_file: &str) -> Content {
    Content::new()
        .file("prompts/hello.md", "Hello.")
        .file("server.yaml", server_file)
}

/// Um canal de cada transporte.
struct Channels {
    listen: Events,
    session: Events,
    sse: Sse,
}

impl Channels {
    async fn open(endpoint: &Endpoint) -> Self {
        let filter = json!({"promptsListChanged": true});
        let (listen, _) = endpoint.listen(json!(5), filter).await;
        let session = Session::open(endpoint, "2025-11-25").await;
        let session = session.get().events().await;
        let (sse, _) = Sse::connect(endpoint).await;
        Self {
            listen,
            session,
            sse,
        }
    }

    async fn assert_closed(mut self) {
        // O servidor encerra a assinatura com a resposta final (004 RF-11).
        let last = self.listen.message().await;
        assert_eq!(last["id"], 5, "{last}");
        assert_eq!(last["result"]["resultType"], "complete");
        self.listen.assert_closed().await;
        self.session.assert_closed().await;
        self.sse.events.assert_closed().await;
    }

    /// Muda a lista de prompts e espera o aviso em todos.
    async fn assert_open(&mut self, server: &Server, prompt: &str) {
        let file = format!("prompts/{prompt}.md");
        server.content().write(&file, "New.");
        self.wait_notice().await;
    }

    async fn wait_notice(&mut self) {
        let channels = [&mut self.listen, &mut self.session, &mut self.sse.events];
        for channel in channels {
            // `server.yaml` também decide as tools automáticas, e a mudança dele
            // pode avisar antes a lista de tools.
            while channel.message().await["method"] != "notifications/prompts/list_changed" {}
        }
    }
}

async fn status(endpoint: &Endpoint) -> u16 {
    let request = endpoint.call("prompts/list", json!({}));
    request.send().await.status.as_u16()
}

/// Espera o servidor aplicar a mudança.
async fn wait_status(endpoint: &Endpoint, expected: u16) {
    eventually("o acesso não mudou", async || {
        (status(endpoint).await == expected).then_some(())
    })
    .await;
}

async fn changed_token_closes_every_channel(mode: Mode) {
    for refresh in ["poll", "watch"] {
        let builder = mode.fast(content(&token(OLD)));
        let server = builder.env("WLM_REFRESH_MODE", refresh).start().await;
        let channels = Channels::open(&server.mcp().token(OLD)).await;
        server.content().write("server.yaml", token(NEW));
        channels.assert_closed().await;

        assert_eq!(status(&server.mcp().token(OLD)).await, 401);
        let mut channels = Channels::open(&server.mcp().token(NEW)).await;
        channels.assert_open(&server, "other").await;
        let logs = format!("{:?}", server.stop().await);
        assert!(!logs.contains(OLD) && !logs.contains(NEW), "{logs}");
    }
}

/// O arquivo do segredo fica fora da pasta montada, e `server.yaml` não muda.
async fn changed_token_file_closes_every_channel(mode: Mode) {
    let secret = Content::new().file("token", OLD);
    let path = secret.path().join("token");
    let file = format!("token:\n  file: {}\n", path.display());
    let server = mode.fast(content(&file)).start().await;
    let channels = Channels::open(&server.mcp().token(OLD)).await;
    secret.write("token", NEW);
    channels.assert_closed().await;
}

async fn channel_of_an_open_server_closes_when_it_asks_for_a_token(mode: Mode) {
    let server = mode.fast(content("name: acme\n")).start().await;
    let channels = Channels::open(&server.mcp()).await;
    // O token novo já era enviado: continua valendo.
    let mut ready = Channels::open(&server.mcp().token(NEW)).await;
    server.content().write("server.yaml", token(NEW));
    channels.assert_closed().await;
    ready.assert_open(&server, "other").await;
}

async fn channel_continues_when_the_server_becomes_open(mode: Mode) {
    let server = mode.fast(content(&token(OLD))).start().await;
    let mut channels = Channels::open(&server.mcp().token(OLD)).await;
    server.content().write("server.yaml", "name: acme\n");
    wait_status(&server.mcp(), 200).await;
    channels.assert_open(&server, "other").await;
}

async fn only_the_global_token_survives_the_removal_of_the_other(mode: Mode) {
    let builder = mode.fast(content(&token(OLD)));
    let server = builder.env("WLM_TOKEN", GLOBAL).start().await;
    let mut global = Channels::open(&server.mcp().token(GLOBAL)).await;
    let local = Channels::open(&server.mcp().token(OLD)).await;
    server.content().write("server.yaml", "name: acme\n");
    local.assert_closed().await;
    global.assert_open(&server, "other").await;
}

/// 005 RF-16: vale a versão anterior enquanto estiver em cache.
async fn broken_server_file_keeps_the_channels(mode: Mode) {
    let server = mode.fast(content(&token(OLD))).start().await;
    let mut channels = Channels::open(&server.mcp().token(OLD)).await;
    server.content().write("server.yaml", "token: [\n");
    let is_error =
        |event: &Value| event["level"] == "error" && event.to_string().contains("server.yaml");
    server.wait_log("erro em server.yaml", is_error).await;
    channels.assert_open(&server, "other").await;

    // Corrigido com o mesmo token, nada muda; com outro, sim.
    server
        .content()
        .write("server.yaml", token(OLD) + "name: fixed\n");
    channels.assert_open(&server, "another").await;
    server.content().write("server.yaml", token(NEW));
    channels.assert_closed().await;
}

/// 005 RF-17: a falta só vale depois de 5 s. Em `watch`, nenhum aviso do sistema
/// chega no fim desse prazo.
async fn removed_server_file_closes_the_channels_when_it_is_confirmed(mode: Mode) {
    let builder = mode.fast(content(&token(OLD))).env("WLM_TOKEN", GLOBAL);
    let server = builder.env("WLM_REFRESH_MODE", "watch").start().await;
    let mut channels = Channels::open(&server.mcp().token(OLD)).await;
    let mut global = Channels::open(&server.mcp().token(GLOBAL)).await;
    let removed = Instant::now();
    server.content().remove("server.yaml");
    // A falta já muda a lista de tools, e o token ainda vale nesse prazo.
    let tools = "notifications/tools/list_changed";
    channels.session.notice(tools).await;
    channels.sse.notice(tools).await;
    channels.assert_closed().await;
    assert!(removed.elapsed() > Duration::from_secs(4));
    global.assert_open(&server, "other").await;
}

async fn other_servers_keep_their_channels() {
    let content = Content::new()
        .file("a/server.yaml", token(OLD))
        .file("b/server.yaml", token(OLD))
        .file("b/prompts/hello.md", "Hello.");
    let server = Server::builder(content).env("WLM_MODE", "multi");
    let server = server.env("WLM_REFRESH_INTERVAL", "100ms").start().await;
    let changed = Channels::open(&server.folder("a").token(OLD)).await;
    let mut kept = Channels::open(&server.folder("b").token(OLD)).await;
    server.content().write("a/server.yaml", token(NEW));
    changed.assert_closed().await;
    server.content().write("b/prompts/other.md", "New.");
    kept.wait_notice().await;
}
