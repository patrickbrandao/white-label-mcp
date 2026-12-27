//! Limites do conteúdo e do acesso: itens por pasta, links entre skills, arquivo
//! do servidor quebrado ou recriado, RAM sob leitores parados e trabalho longo em
//! um só pedido (003 RF-04, 005 RF-05, RF-17 e RF-18, 007 RF-08, 008 RF-04 e
//! RF-05).
//!
//! verify: content cache protocol

#[macro_use]
mod common;

use std::{
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use common::{Content, Mode, Server, eventually, mcp::INVALID_PARAMS};
use serde_json::json;

mcp_tests! {
    both_modes: [
        folder_above_the_limit_is_an_error,
        links_stay_inside_the_skill,
        server_file_created_broken_closes_the_server,
        recreated_server_file_never_opens_the_server,
        removed_server_file_opens_the_server_in_the_end,
    ]
    once: [
        stalled_readers_respect_the_cache_limit,
        prompt_with_many_citations_and_too_many_arguments,
        huge_files_do_not_block_the_others,
    ]
}

/// 005 RF-18: erro, nunca uma lista incompleta.
async fn folder_above_the_limit_is_an_error(mode: Mode) {
    let mut content = Content::new();
    for index in 0..1025 {
        content = content
            .file(&format!("prompts/p{index}.md"), "Hello.")
            .file(&format!("tools/t{index}.yaml"), "command: [\"true\"]\n")
            .file(&format!("resources/r{index}.txt"), "x");
    }
    let builder = mode.builder(content).env("WLM_CACHE_MAX_BYTES", "512KiB");
    let server = builder.start().await;
    for kind in ["resources", "prompts", "tools"] {
        let request = server.mcp().call(&format!("{kind}/list"), json!({}));
        let reply = request.send().await.message();
        assert!(reply["error"].is_object(), "{kind}: {reply}");
    }
}

/// 003 RF-04: em cada skill, o destino não sai da própria pasta.
async fn links_stay_inside_the_skill(mode: Mode) {
    let skill = "---\nname: a\ndescription: x\n---\n";
    let content = Content::new()
        .file("skills/a/SKILL.md", skill)
        .file("skills/broken/secret.md", "SECRET")
        .file("skills/.hidden/secret.md", "SECRET")
        .link("skills/a/other.md", "../broken/secret.md")
        .link("skills/a/hidden", "../.hidden");
    let server = mode.builder(content).start().await;
    for path in ["other.md", "hidden/secret.md"] {
        let params = json!({"uri": format!("skill://a/{path}")});
        let reply = server.mcp().call("resources/read", params).send().await;
        let reply = reply.message();
        assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{path}: {reply}");
    }
}

/// 008 RF-05: quem cria o arquivo para proteger o servidor e erra não pode
/// deixá-lo aberto.
async fn server_file_created_broken_closes_the_server(mode: Mode) {
    let server = mode.fast(Content::new().file("prompts/a.md", "x"));
    let server = server.start().await;
    let status = async || {
        let request = server.mcp().call("prompts/list", json!({}));
        request.send().await.status.as_u16()
    };
    assert_eq!(status().await, 200);
    let broken = "token:\n  valeu: secret\n";
    server.content().write("server.yaml", broken);
    eventually("o servidor continuou aberto", async || {
        (status().await == 503).then_some(())
    })
    .await;
}

fn assert_grown(server: &Server, before: u64, limit_mib: u64) {
    let used = server.resident_memory().saturating_sub(before) / 1024;
    assert!(used < limit_mib, "{used} MiB");
}

/// 005 RF-04: o que já saiu do cache, mas ainda é enviado, também ocupa RAM.
async fn stalled_readers_respect_the_cache_limit() {
    let mut content = Content::new();
    for index in 0..150 {
        content = content.file(&format!("resources/{index}.txt"), vec![b'x'; 500_000]);
    }
    let server = Mode::Single.builder(content).start().await;
    server.mcp().list("resources").await;
    let before = server.resident_memory();
    let mut open = Vec::new();
    for index in 0..150 {
        let params = json!({"uri": format!("wlm://resources/{index}.txt")});
        open.push(server.mcp().call("resources/read", params).open().await);
    }
    // O teto do cache é de 16 MiB.
    assert_grown(&server, before, 40);
}

const PROTECTED: &str = "token:\n  value: secret\n";

/// 005 RF-17: o Git e muitos editores apagam e recriam o arquivo.
async fn recreated_server_file_never_opens_the_server(mode: Mode) {
    let content = Content::new()
        .file("prompts/a.md", "x")
        .file("server.yaml", PROTECTED);
    // Com a liberação por ociosidade no meio das trocas.
    let builder = mode.fast(content).env("WLM_IDLE_TIMEOUT", "300ms");
    let server = builder.start().await;
    let status = async |token: Option<&str>| {
        let endpoint = server.mcp();
        let endpoint = match token {
            Some(token) => endpoint.token(token),
            None => endpoint,
        };
        let request = endpoint.call("prompts/list", json!({}));
        request.send().await.status.as_u16()
    };
    assert_eq!(status(Some("secret")).await, 200);

    let stop = Arc::new(AtomicBool::new(false));
    let mut folder = server.content().path().to_owned();
    if mode == Mode::Multi {
        folder.push(common::FOLDER);
    }
    let swap = thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            let yaml = folder.join("server.yaml");
            let json = folder.join("server.json");
            for round in 0_u64.. {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                // Ausências curtas e longas, com troca de formato.
                fs::remove_file(&yaml).unwrap();
                thread::sleep(Duration::from_millis(round * 37 % 300));
                fs::write(&json, r#"{"token": {"value": "secret"}}"#).unwrap();
                thread::sleep(Duration::from_millis(round * 53 % 200));
                fs::remove_file(&json).unwrap();
                fs::write(&yaml, PROTECTED).unwrap();
                thread::sleep(Duration::from_millis(round * 71 % 400));
            }
        }
    });
    let started = Instant::now();
    let mut refused = 0;
    while started.elapsed() < Duration::from_secs(4) {
        // Indisponível também serve, sem uma versão anterior em cache.
        let status = status(None).await;
        assert!([401, 503].contains(&status), "{status}");
        refused += 1;
        // Às vezes, uma pausa em que o servidor fica ocioso.
        let pause = if refused % 50 == 0 { 400 } else { 5 };
        tokio::time::sleep(Duration::from_millis(pause)).await;
    }
    stop.store(true, Ordering::Relaxed);
    swap.join().unwrap();
    assert!(refused > 20, "{refused}");
    eventually("o token deixou de valer", async || {
        (status(Some("secret")).await == 200).then_some(())
    })
    .await;
}

/// Apagar o arquivo de propósito continua funcionando.
async fn removed_server_file_opens_the_server_in_the_end(mode: Mode) {
    let content = Content::new()
        .file("prompts/a.md", "x")
        .file("server.yaml", PROTECTED);
    let server = mode.fast(content).start().await;
    let status = async || {
        let request = server.mcp().call("prompts/list", json!({}));
        request.send().await.status.as_u16()
    };
    assert_eq!(status().await, 401);
    server.content().remove("server.yaml");
    let removed = Instant::now();
    eventually("o acesso não abriu", async || {
        (status().await == 200).then_some(())
    })
    .await;
    assert!(removed.elapsed() > Duration::from_secs(4));
}

/// 28 mil citações do último de 256 argumentos; com um a mais, é inválido.
async fn prompt_with_many_citations_and_too_many_arguments() {
    let prompt = |arguments: usize| {
        let names = (0..arguments).map(|it| format!("  - name: a{it}\n"));
        let last = format!("{{{{a{}}}}}", arguments - 1);
        let names = names.collect::<String>();
        format!("---\narguments:\n{names}---\n{}", last.repeat(28_000))
    };
    let content = Content::new()
        .file("prompts/many.md", prompt(256))
        .file("prompts/too-many.md", prompt(257));
    let server = Mode::Single.builder(content).start().await;
    let get = |name: &str| {
        let params = json!({"name": name, "arguments": {"a255": "x"}});
        server.mcp().call("prompts/get", params)
    };
    let result = get("many").send().await.result();
    let text = result["messages"][0]["content"]["text"].as_str().unwrap();
    assert!(text == "x".repeat(28_000));
    let reply = get("too-many").send().await.message();
    assert_eq!(reply["error"]["code"], INVALID_PARAMS, "{reply}");
    server
        .wait_log("limite de argumentos", |event| {
            event["file"] == "prompts/too-many.md"
                && event["reason"].as_str().unwrap().contains("256 arguments")
        })
        .await;
}

/// 007 RF-08: saber se um arquivo é texto exige percorrê-lo inteiro, sem
/// ocupar o disco até o fim.
async fn huge_files_do_not_block_the_others() {
    let content = Content::new().file("prompts/a.md", "x");
    fs::create_dir(content.path().join("resources")).unwrap();
    for index in 0..4 {
        let path = content.path().join(format!("resources/{index}"));
        // Sem ocupar o disco: só zeros, que são texto válido.
        fs::File::create(path).unwrap().set_len(20 << 30).unwrap();
    }
    let server = Mode::Single.builder(content).start().await;
    let mut readers = tokio::task::JoinSet::new();
    for index in 0..4 {
        let params = json!({"uri": format!("wlm://resources/{index}")});
        let request = server.mcp().call("resources/read", params);
        readers.spawn(async move { drop(request.open().await) });
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let request = server.mcp().call("prompts/get", json!({"name": "a"}));
    request.send().await.result();
    let elapsed = started.elapsed();
    assert!(
        readers.try_join_next().is_none(),
        "as leituras já terminaram"
    );
    assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}
