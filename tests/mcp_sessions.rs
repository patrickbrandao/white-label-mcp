//! Streamable HTTP das versões com `initialize`: negociação, sessão, canal de
//! avisos e encerramento (004 RF-01 e RF-13 a RF-19).

#[macro_use]
mod common;

use std::{collections::HashSet, time::Duration};

use common::{
    Content, Mode,
    mcp::{
        INVALID_REQUEST, LEGACY, METHOD_NOT_FOUND, PARSE_ERROR, Session, UNSUPPORTED_VERSION,
        message,
    },
};
use reqwest::Method;
use serde_json::json;

mcp_tests! {
    both_modes: [
        initialize_describes_the_server,
        initialize_works_without_any_content,
        initialize_negotiates_the_version,
        missing_session_is_refused,
        unknown_session_is_not_found,
        unused_session_expires,
        delete_ends_only_its_session,
        least_recently_used_session_gives_place,
        client_with_many_sessions_does_not_end_the_others,
        change_notices_reach_the_channel,
        change_right_after_the_channel_opens_is_not_lost,
        unsupported_version_header_is_refused,
        unknown_methods_and_bad_messages_are_refused,
    ]
}

fn content() -> Content {
    Content::new()
        .file("INSTRUCTIONS.md", "Use the prompts.\n")
        .file(
            "server.yaml",
            "name: acme\ntitle: Acme support\nversion: 1.2.0\n",
        )
        .file("prompts/hello.md", "Hello.")
        .file("resources/note.txt", "A note.")
        .file(
            "tools/echo.yaml",
            "description: Echo\ncommand: [\"echo\", \"hi\"]\n",
        )
}

async fn initialize_describes_the_server(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let mut ids = HashSet::new();
    for version in LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        let info = &session.info;
        let instructions = info["instructions"].as_str().unwrap();
        assert_eq!(instructions.trim_end(), "Use the prompts.");
        assert_eq!(info["serverInfo"]["name"], "acme");
        assert_eq!(info["serverInfo"]["version"], "1.2.0");
        // `title` só existe a partir de 2025-06-18.
        if version != "2025-03-26" {
            assert_eq!(info["serverInfo"]["title"], "Acme support");
        }

        let capabilities = &info["capabilities"];
        for kind in ["tools", "prompts", "resources"] {
            assert_eq!(capabilities[kind]["listChanged"], true, "{info}");
        }
        // RF-19 e "Capacidades não oferecidas".
        assert_ne!(capabilities["resources"]["subscribe"], true, "{info}");
        assert!(capabilities.get("logging").is_none(), "{info}");
        assert!(capabilities.get("completions").is_none(), "{info}");

        // RF-14: 128 bits ocupam 22 caracteres em Base64 e 32 em hexadecimal.
        assert!(session.id.len() >= 22, "{}", session.id);
        assert!(session.id.bytes().all(|byte| byte.is_ascii_graphic()));
        ids.insert(session.id);
    }
    assert_eq!(ids.len(), LEGACY.len());
}

/// RF-01 e os valores padrão de 003.
async fn initialize_works_without_any_content(mode: Mode) {
    let server = mode.builder(Content::new()).start().await;
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    assert!(session.info.get("instructions").is_none());
    let name = match mode {
        Mode::Single => "white-label-mcp",
        Mode::Multi => common::FOLDER,
    };
    assert_eq!(session.info["serverInfo"]["name"], name);
    assert_eq!(session.info["serverInfo"]["version"], "0.0.0");
}

/// A versão pedida, se atendida neste transporte; senão, a mais nova das que têm
/// `initialize`.
async fn initialize_negotiates_the_version(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let endpoint = server.mcp();
    for requested in ["2099-01-01", "1.0", "2026-07-28"] {
        let info = endpoint.initialize(requested).send().await.result();
        assert_eq!(info["protocolVersion"], "2025-11-25", "{requested}");
    }
    for version in LEGACY {
        let info = endpoint.initialize(version).send().await.result();
        assert_eq!(info["protocolVersion"], version);
    }
}

async fn missing_session_is_refused(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for version in LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        for request in [
            session.call("prompts/list", json!({})),
            session.get(),
            session.delete(),
        ] {
            let reply = request.without("mcp-session-id").send().await;
            assert_eq!(reply.status, 400, "{version}: {reply:#?}");
        }
        assert!(session.is_alive().await);
    }
}

async fn unknown_session_is_not_found(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for version in LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        // Do mesmo tamanho, muito longo e com caracteres inesperados.
        let similar = "0".repeat(session.id.len());
        for id in [similar, "x".repeat(4000), "../a b%00".to_owned()] {
            for request in [
                session.call("prompts/list", json!({})),
                session.get(),
                session.delete(),
            ] {
                let reply = request.header("mcp-session-id", &id).send().await;
                assert_eq!(reply.status, 404, "{version}: {reply:#?}");
            }
        }
    }
}

async fn unused_session_expires(mode: Mode) {
    let builder = mode.builder(content()).env("WLM_SESSION_TIMEOUT", "300ms");
    let server = builder.start().await;
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    // Cada uso renova o prazo.
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(session.is_alive().await);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!session.is_alive().await);
    assert_eq!(session.get().send().await.status, 404);

    // É o que um cliente faz ao receber 404.
    assert!(
        Session::open(&server.mcp(), "2025-11-25")
            .await
            .is_alive()
            .await
    );
}

async fn delete_ends_only_its_session(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for version in LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        let other = Session::open(&server.mcp(), version).await;
        let mut channel = session.get().events().await;

        let reply = session.delete().send().await;
        assert!(reply.status.is_success(), "{reply:#?}");
        assert!(!session.is_alive().await);
        assert_eq!(session.delete().send().await.status, 404);
        // Senão, a conexão ficaria aberta sem dono.
        channel.assert_closed().await;
        assert!(other.is_alive().await);
    }
}

async fn least_recently_used_session_gives_place(mode: Mode) {
    let builder = mode.builder(content()).env("WLM_SESSION_MAX", "2");
    let server = builder.start().await;
    let endpoint = server.mcp();
    let open = || Session::open(&endpoint, "2025-11-25");
    let (first, second) = (open().await, open().await);
    assert!(first.is_alive().await);

    let third = open().await;
    assert!(!second.is_alive().await);
    assert!(first.is_alive().await);
    assert!(third.is_alive().await);
}

/// RF-18. O IPv6 é contado por bloco: trocar de endereço não ajuda.
async fn client_with_many_sessions_does_not_end_the_others(mode: Mode) {
    let builder = mode.builder(content()).env("WLM_SESSION_MAX", "4");
    let server = builder.start().await;
    let endpoint = server.mcp();
    let open = async |ip: &str| {
        let endpoint = endpoint.with("x-forwarded-for", ip);
        Session::open(&endpoint, "2025-11-25").await
    };
    let others = [open("45.80.10.1").await, open("2804:1:2:4::1").await];
    let mut last = open("2804:1:2:3::1").await;
    for address in 2..20 {
        last = open(&format!("2804:1:2:3::{address}")).await;
    }
    for session in others.iter().chain([&last]) {
        assert!(session.is_alive().await);
    }
}

/// RF-16 e RF-19: os três avisos, e só quando a lista muda.
async fn change_notices_reach_the_channel(mode: Mode) {
    let server = mode.fast(content()).start().await;
    for version in LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        for kind in ["tools", "prompts", "resources"] {
            let reply = session.call(&format!("{kind}/list"), json!({}));
            reply.send().await.result();
        }
        let mut channel = session.get().events().await;

        // Conteúdo de um resource não faz parte da lista.
        let content = server.content();
        content.write("resources/note.txt", format!("Changed: {version}"));
        channel.assert_silent(Duration::from_millis(300)).await;

        content.write(
            "prompts/hello.md",
            format!("---\ndescription: For {version}\n---\nHi."),
        );
        channel.notice("notifications/prompts/list_changed").await;
        content.write(&format!("resources/{version}.txt"), "new");
        channel.notice("notifications/resources/list_changed").await;
        content.remove("tools/echo.yaml");
        channel.notice("notifications/tools/list_changed").await;

        let tool = "description: Echo\ncommand: [\"echo\", \"hi\"]\n";
        content.write("tools/echo.yaml", tool);
        channel.notice("notifications/tools/list_changed").await;
    }
}

/// A especificação exige 400 para um cabeçalho de versão não atendida.
/// RF-11 e RF-16, sem nenhuma lista em cache.
async fn change_right_after_the_channel_opens_is_not_lost(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    let mut channel = session.get().events().await;
    server.content().write("prompts/new.md", "New.");
    let method = "notifications/prompts/list_changed";
    channel.notice(method).await;
    let reply = session.call("prompts/list", json!({})).send().await;
    let prompts = &reply.result()["prompts"];
    assert_eq!(prompts.as_array().unwrap().len(), 2);
}

async fn unsupported_version_header_is_refused(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    for version in ["2099-01-01", "latest"] {
        let request = session.call("prompts/list", json!({}));
        let reply = request.header("mcp-protocol-version", version).send().await;
        reply.assert_error(400, UNSUPPORTED_VERSION);
        let error = reply.error();
        assert_eq!(error["data"]["requested"], version, "{error}");
    }
}

async fn unknown_methods_and_bad_messages_are_refused(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for version in LEGACY {
        let session = Session::open(&server.mcp(), version).await;
        // RF-19: assinaturas são só da versão nova, assim como `server/discover`
        // e `subscriptions/listen`.
        for method in [
            "unknown/method",
            "resources/subscribe",
            "resources/unsubscribe",
            "logging/setLevel",
            "server/discover",
            "subscriptions/listen",
        ] {
            let params = json!({"uri": "wlm://resources/note.txt"});
            let error = session.call(method, params).send().await.error();
            assert_eq!(error["code"], METHOD_NOT_FOUND, "{version} {method}");
        }

        let templates = session.call("resources/templates/list", json!({}));
        let templates = templates.send().await.result();
        assert_eq!(templates["resourceTemplates"], json!([]));

        let reply = session.post(b"{\"jsonrpc\":".to_vec()).send().await;
        reply.assert_error(400, PARSE_ERROR);
        let mut wrong = message(json!(1), "ping", json!({}));
        wrong["jsonrpc"] = json!("1.0");
        for body in [wrong, json!("ping"), json!({"jsonrpc": "2.0", "id": 1})] {
            let error = session.post(body).send().await;
            let error: serde_json::Value = serde_json::from_str(&error.body).unwrap();
            assert_eq!(error["error"]["code"], INVALID_REQUEST, "{error}");
        }
        assert!(session.is_alive().await);
    }

    let request = server.mcp().http(Method::PUT, "/mcp");
    assert_eq!(request.send().await.status, 405);
}
