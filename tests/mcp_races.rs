//! Conteúdo que muda durante a leitura, liberação durante o uso e RAM depois de
//! muitas conexões (003 RF-04, 004 RF-16 a RF-18 e RF-24, 005 RF-06, RF-12 e
//! RF-13).

#[macro_use]
mod common;

use std::{
    fs,
    os::unix::fs::symlink,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    Content, Mode,
    mcp::{Client, Request, Session, Sse},
};
use serde_json::{Value, json};
use tokio::time::sleep;

mcp_tests! {
    both_modes: [slow_reader_survives_the_idle_release]
    once: [
        swapping_a_file_for_a_link_never_leaks,
        answer_is_cut_if_the_file_changes,
        abandoned_connections_leave_no_memory,
    ]
}

/// Para a thread do teste também quando ele falha.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

const LARGE: usize = 6 * 1024 * 1024;

fn read_large(server: &common::Server) -> Request {
    let params = json!({"uri": "wlm://resources/large.bin"});
    server.mcp().call("resources/read", params)
}

fn large(seed: usize) -> Vec<u8> {
    (0..LARGE).map(|i| ((i + seed) % 251) as u8).collect()
}

/// 003 RF-04: não há intervalo entre conferir e abrir em que um link passe.
async fn swapping_a_file_for_a_link_never_leaks() {
    let outside = Content::new().file("note.txt", "SECRET");
    let content = Content::new()
        .file("resources/note.txt", "inside")
        .file("resources/folder/note.txt", "inside");
    // Sem cache, cada leitura vai ao disco.
    let builder = Mode::Single
        .fast(content)
        .env("WLM_CACHE_MAX_BYTES", "1KiB");
    let server = builder.env("WLM_CACHE_MAX_FILE", "1KiB").start().await;

    let stop = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(Arc::clone(&stop));
    let (root, target) = (
        server.content().path().to_owned(),
        outside.path().to_owned(),
    );
    let swap = std::thread::spawn(move || {
        let (partial, resources) = (root.join(".swap"), root.join("resources"));
        let (file, folder) = (resources.join("note.txt"), resources.join("folder"));
        while !stop.load(Ordering::Relaxed) {
            symlink(target.join("note.txt"), &partial).unwrap();
            fs::rename(&partial, &file).unwrap();
            fs::write(&partial, "inside").unwrap();
            fs::rename(&partial, &file).unwrap();

            fs::rename(&folder, &partial).unwrap();
            symlink(&target, &folder).unwrap();
            fs::remove_file(&folder).unwrap();
            fs::rename(&partial, &folder).unwrap();
        }
    });
    let mut client = Client::Modern(server.mcp());
    let mut found = 0;
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(2) {
        for path in ["note.txt", "folder/note.txt"] {
            // No meio de uma troca, o arquivo pode não existir.
            if let Ok(text) = client.text(&format!("wlm://resources/{path}")).await {
                assert_eq!(text, "inside", "{path}");
                found += 1;
            }
        }
    }
    assert!(!swap.is_finished(), "a troca parou");
    assert!(found > 100, "{found}");
}

/// 005 RF-13: uma resposta em andamento conta como uso.
async fn slow_reader_survives_the_idle_release(mode: Mode) {
    let file = large(0);
    let content = Content::new().file("resources/large.bin", &file);
    let builder = mode.fast(content).env("WLM_IDLE_TIMEOUT", "100ms");
    let server = builder.start().await;
    let mut response = read_large(&server).open().await;
    let mut body = Vec::new();
    while let Some(bytes) = response.chunk().await.unwrap() {
        // Várias pausas maiores que o prazo de ociosidade.
        if body.len() / (LARGE / 3) < (body.len() + bytes.len()) / (LARGE / 3) {
            sleep(Duration::from_millis(400)).await;
        }
        body.extend_from_slice(&bytes);
    }
    let message: Value = serde_json::from_slice(&body).unwrap();
    let blob = &message["result"]["contents"][0]["blob"];
    assert!(STANDARD.decode(blob.as_str().unwrap()).unwrap() == file);
}

/// O cliente percebe a falha, em vez de receber partes de duas versões.
async fn answer_is_cut_if_the_file_changes() {
    let content = Content::new().file("resources/large.bin", large(0));
    let server = Mode::Single.builder(content).start().await;
    let mut response = read_large(&server).open().await;
    assert!(response.chunk().await.unwrap().is_some());
    server.content().write("resources/large.bin", large(1));
    let end = loop {
        match response.chunk().await {
            Ok(Some(_)) => {}
            end => break end,
        }
    };
    assert!(
        end.is_err(),
        "a resposta terminou como se estivesse completa"
    );
}

/// 004 RF-16 a RF-18 e RF-24: sessões, canais e conexões que os clientes deixam
/// para trás não se acumulam.
async fn abandoned_connections_leave_no_memory() {
    let content = Content::new().file("prompts/hello.md", "Hello.");
    let builder = Mode::Single.builder(content).env("WLM_SESSION_MAX", "50");
    let server = builder.start().await;
    let endpoint = server.mcp();
    let round = async |count: usize| {
        for _ in 0..count {
            let session = Session::open(&endpoint, "2025-11-25").await;
            drop(session.get().events().await);
            drop(Sse::open(&endpoint).await);
            let wanted = json!({"promptsListChanged": true});
            drop(endpoint.listen(json!(1), wanted).await);
        }
        server.resident_memory()
    };
    let before = round(150).await;
    let after = round(600).await;
    let grown = after.saturating_sub(before);
    assert!(grown < 3 * 1024, "{before} KiB, depois {after} KiB");
}
