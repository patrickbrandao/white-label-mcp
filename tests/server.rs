//! Ciclo de vida do processo, com o binário real, e garantias do apoio aos
//! testes de integração.

mod common;

use std::{
    collections::HashSet,
    panic::{AssertUnwindSafe, catch_unwind},
};

use common::{Content, Server, Signal, client, process_exists};

#[tokio::test]
async fn serves_healthz_and_stops_without_leaving_a_process() {
    let server = Server::builder(Content::new()).start().await;
    let pid = server.pid();
    let folder = server.content().path().to_owned();

    let response = client().get(server.url("/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.text().await.unwrap(), "ok\n");

    let exit = server.stop().await;
    assert_eq!(exit.status.code(), Some(0), "{exit:#?}");
    assert_eq!(exit.event("stopping")["signal"], "SIGTERM");
    assert_eq!(exit.logs.last().unwrap()["event"], "stopped");
    assert_eq!(exit.stderr, "");
    assert!(!process_exists(pid));
    assert!(!folder.exists());
}

/// 010 RF-13: toda linha é JSON e tem os quatro campos comuns.
#[tokio::test]
async fn every_log_line_has_the_common_fields() {
    let server = Server::builder(Content::new()).start().await;
    let exit = server.stop().await;
    for event in &exit.logs {
        for field in ["ts", "level", "event", "server"] {
            assert!(event.get(field).is_some(), "falta `{field}` em {event}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_servers_share_neither_port_nor_folder() {
    let starting: Vec<_> = (0..8)
        .map(|_| tokio::spawn(Server::builder(Content::example()).start()))
        .collect();
    let mut servers = Vec::new();
    for server in starting {
        servers.push(server.await.unwrap());
    }

    let ports: HashSet<_> = servers.iter().map(|s| s.address.port()).collect();
    let folders: HashSet<_> = servers.iter().map(|s| s.content().path()).collect();
    assert_eq!((ports.len(), folders.len()), (8, 8));
    for server in servers {
        let response = client().get(server.url("/healthz")).send().await.unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(server.stop().await.status.code(), Some(0));
    }
}

#[tokio::test]
async fn a_failing_test_does_not_leave_a_process() {
    let server = Server::builder(Content::new()).start().await;
    let pid = server.pid();
    let folder = server.content().path().to_owned();
    assert!(process_exists(pid));

    // `resume_unwind` não escreve na saída, ao contrário de `panic!`.
    let result = catch_unwind(AssertUnwindSafe(move || {
        let _server = server;
        std::panic::resume_unwind(Box::new("falha simulada"));
    }));
    assert!(result.is_err());
    assert!(!process_exists(pid));
    assert!(!folder.exists());
}

#[tokio::test]
async fn sigint_also_stops_cleanly() {
    let server = Server::builder(Content::new()).start().await;
    server.signal(Signal::INT);
    server.wait_event("stopping").await;
    assert_eq!(server.wait_exit().await.status.code(), Some(0));
}

/// 003 RF-12: a mensagem cita a variável.
#[tokio::test]
async fn invalid_configuration_prevents_the_startup() {
    let exit = Server::builder(Content::new())
        .env("WLM_LISTEN", "nowhere")
        .run_to_exit()
        .await;
    assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
    assert_eq!(exit.event("invalid_config")["variable"], "WLM_LISTEN");
}

#[tokio::test]
async fn missing_folder_prevents_the_startup() {
    let exit = Server::builder(Content::new())
        .env("WLM_ROOT", "/wlm-does-not-exist")
        .run_to_exit()
        .await;
    assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
    let error = exit.event("startup_failed")["error"].as_str().unwrap();
    assert!(error.contains("WLM_ROOT"), "{error}");
}
