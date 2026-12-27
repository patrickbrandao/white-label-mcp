//! Métricas de cache e de sessões lidas em `/metrics` (010 RF-18 e RF-19). A da
//! fila das tools está em `tools_limits`.
//! verify: cache transport

#[macro_use]
mod common;

use std::time::{Duration, Instant};

use common::{Content, Metrics, Mode, Server, eventually, mcp::Session};
use serde_json::json;

mcp_tests! {
    both_modes: [
        idle_release_is_counted,
        expired_session_is_not_counted,
        deleted_session_is_not_counted,
    ]
}

const SESSIONS: &str = r#"wlm_sessions{transport="streamable-http"}"#;

/// Inicia o servidor com as métricas ligadas e um prazo curto em `variable`.
async fn start(mode: Mode, variable: &str, time: Duration) -> (Server, Metrics) {
    let content = Content::new().file("resources/note.txt", "A note.");
    let builder = mode
        .builder(content)
        .env("WLM_METRICS_LISTEN", "127.0.0.1:0")
        .env(variable, &format!("{}ms", time.as_millis()));
    let server = builder.start().await;
    let metrics = Metrics::new(&server).await;
    (server, metrics)
}

/// 005 RF-12.
async fn idle_release_is_counted(mode: Mode) {
    let idle = Duration::from_millis(500);
    let (server, metrics) = start(mode, "WLM_IDLE_TIMEOUT", idle).await;
    let read = async || {
        let series = [
            "wlm_cache_idle_releases_total",
            "wlm_cache_items",
            "wlm_cache_bytes",
        ];
        metrics.read(series).await
    };
    assert_eq!(read().await, [0, 0, 0]);

    for count in 1..=2 {
        let used = Instant::now();
        let params = json!({"uri": "wlm://resources/note.txt"});
        let reply = server.mcp().call("resources/read", params).send().await;
        assert_eq!(reply.result()["contents"][0]["text"], "A note.");
        eventually("a liberação não foi contada", async || {
            let [releases, items, bytes] = read().await;
            if releases < count {
                // Ler as métricas não libera nem renova o cache.
                assert!(items > 0 && bytes > 0, "{items} itens, {bytes} bytes");
                return None;
            }
            assert!(used.elapsed() >= idle, "{:?}", used.elapsed());
            assert_eq!([releases, items, bytes], [count, 0, 0]);
            Some(())
        })
        .await;
    }
}

/// 004 RF-15: a sessão vencida sai da conta sem depender de outra requisição.
async fn expired_session_is_not_counted(mode: Mode) {
    let limit = Duration::from_secs(1);
    let (server, metrics) = start(mode, "WLM_SESSION_TIMEOUT", limit).await;
    assert_eq!(metrics.read([SESSIONS]).await, [0]);

    let opened = Instant::now();
    let session = Session::open(&server.mcp(), "2025-11-25").await;
    eventually("a sessão vencida continua na conta", async || {
        let [open] = metrics.read([SESSIONS]).await;
        if open == 0 {
            // Antes do prazo, zero seria uma sessão que não foi contada.
            assert!(opened.elapsed() >= limit, "{:?}", opened.elapsed());
            return Some(());
        }
        assert_eq!(open, 1);
        None
    })
    .await;
    assert!(!session.is_alive().await);
}

/// 004 RF-16: a conta cai assim que o `DELETE` é respondido.
async fn deleted_session_is_not_counted(mode: Mode) {
    let hour = Duration::from_secs(3600);
    let (server, metrics) = start(mode, "WLM_SESSION_TIMEOUT", hour).await;
    let first = Session::open(&server.mcp(), "2025-11-25").await;
    let second = Session::open(&server.mcp(), "2025-06-18").await;
    assert_eq!(metrics.read([SESSIONS]).await, [2]);
    for (session, left) in [(first, 1), (second, 0)] {
        let reply = session.delete().send().await;
        assert!(reply.status.is_success(), "{reply:#?}");
        assert_eq!(metrics.read([SESSIONS]).await, [left]);
    }
}
