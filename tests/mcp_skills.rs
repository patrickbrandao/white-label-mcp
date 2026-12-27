//! Skills pela extensão oficial e pelas tools automáticas (007 RF-11 a RF-17 e
//! RF-20).

#[macro_use]
mod common;

use std::{
    io::Write,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use common::{
    Content, FOLDER, Metrics, Mode, Server, eventually,
    mcp::{Client, INVALID_PARAMS, values},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mcp_tests! {
    both_modes: [
        digests_match_the_content,
        digest_follows_a_change,
        only_files_that_were_read_stay_in_the_cache,
        clients_without_the_extension_use_the_tools,
        skill_tools_can_be_turned_off,
        paths_outside_the_skill_do_not_exist,
        file_that_keeps_changing_does_not_break_the_list,
        skill_over_the_limit_leaves_every_way,
        skill_broken_before_it_was_read_leaves_every_way,
    ]
}

const SKILL: &str =
    "---\nname: demo\ndescription: Example.\nlicense: MIT\nmetadata:\n  a: [1, x]\n---\nUse it.\n";

fn content() -> Content {
    Content::new()
        .file("skills/demo/SKILL.md", SKILL)
        .file("skills/demo/docs/guia rápido.md", "Olá, 世界.")
        .file("skills/demo/data.bin", [0xff, 0, 1])
}

async fn skill(client: &mut Client) -> Value {
    let params = json!({"uri": "skill://demo/SKILL.md"});
    let result = client.request("skills/get", params).await.unwrap();
    result["skill"].clone()
}

fn digest(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

/// RF-11, RF-13 e RF-20.
async fn digests_match_the_content(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let mut client = Client::Modern(server.mcp());
    let skill = skill(&mut client).await;
    let front = json!({
        "name": "demo", "description": "Example.", "license": "MIT", "metadata": {"a": [1, "x"]},
    });
    assert_eq!(skill["frontmatter"], front);
    let files = skill["resources"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    let texts = [SKILL.as_bytes(), "Olá, 世界.".as_bytes(), &[0xff, 0, 1]];
    for text in texts {
        let found = files.iter().find(|file| file["digest"] == digest(text));
        let file = found.unwrap_or_else(|| panic!("{files:?}"));
        assert_eq!(file["size"], text.len());
        let read = client.read(file["uri"].as_str().unwrap()).await.unwrap();
        match std::str::from_utf8(text) {
            Ok(text) => assert_eq!(read["text"], text),
            Err(_) => assert_eq!(read["blob"], "/wAB"),
        }
    }
    let list = client.request("skills/list", json!({})).await.unwrap();
    assert_eq!(list["skills"], json!([skill]));
    let listed = client.list("resources").await;
    assert_eq!(values(&listed, "uri"), ["skill://demo/SKILL.md"]);
    let unknown = json!({"uri": "skill://other/SKILL.md"});
    let error = client.request("skills/get", unknown).await.unwrap_err();
    assert_eq!(error["code"], INVALID_PARAMS);
}

/// RF-14.
async fn digest_follows_a_change(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let mut client = Client::Modern(server.mcp());
    skill(&mut client).await;
    let path = "skills/demo/data.bin";
    server.content().write(path, "changed");
    eventually("o digest não mudou", async || {
        let text = skill(&mut client).await.to_string();
        text.contains(&digest(b"changed")).then_some(())
    })
    .await;
    let text = client.text("skill://demo/data.bin").await.unwrap();
    assert_eq!(text, "changed");
}

/// RF-13: do cálculo dos digests, só eles ficam na RAM.
async fn only_files_that_were_read_stay_in_the_cache(mode: Mode) {
    const SIZE: u64 = 300 * 1024;
    let text = "x".repeat(SIZE.try_into().unwrap());
    let content = content().file("skills/demo/large.txt", &text);
    let builder = mode.builder(content);
    let server = builder
        .env("WLM_METRICS_LISTEN", "127.0.0.1:0")
        .start()
        .await;
    let metrics = Metrics::new(&server).await;
    let cached = async || metrics.read(["wlm_cache_bytes"]).await[0];

    let mut client = Client::Modern(server.mcp());
    let list = client.request("skills/list", json!({})).await.unwrap();
    assert!(list.to_string().contains(&digest(text.as_bytes())));
    skill(&mut client).await;
    client.list("resources").await;
    client.call_tool("list_skills", json!({})).await.unwrap();
    let listed = cached().await;
    assert!(0 < listed && listed < SIZE / 2, "{listed}");

    let read = client.text("skill://demo/large.txt").await.unwrap();
    assert!(read == text);
    let read = cached().await;
    assert!(read >= listed + SIZE, "{listed}, depois {read}");
}

/// RF-16, em todas as versões.
async fn clients_without_the_extension_use_the_tools(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let tools = client.list("tools").await;
        assert_eq!(values(&tools, "name"), ["list_skills", "read_skill"]);
        let list = client.call_tool("list_skills", json!({})).await.unwrap();
        let text = list["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("demo") && text.contains("Example."), "{text}");
        for (arguments, expected) in [
            (json!({"name": "demo"}), SKILL),
            (
                json!({"name": "demo", "file": "docs/guia rápido.md"}),
                "Olá, 世界.",
            ),
        ] {
            let read = client.call_tool("read_skill", arguments).await.unwrap();
            assert_eq!(read["content"][0]["text"], expected);
        }
        let binary = json!({"name": "demo", "file": "data.bin"});
        let read = client.call_tool("read_skill", binary).await.unwrap();
        assert_eq!(read["isError"], true, "{read}");
        let text = client.text("skill://demo/SKILL.md").await.unwrap();
        assert_eq!(text, SKILL);
    }
}

/// RF-17: o arquivo do servidor vale sobre a variável.
async fn skill_tools_can_be_turned_off(mode: Mode) {
    for (variable, file, expected) in [
        ("false", "name: x\n", 0),
        ("false", "skillTools: true\n", 2),
        ("true", "skillTools: false\n", 0),
    ] {
        let content = content().file("server.yaml", file);
        let builder = mode.builder(content).env("WLM_SKILL_TOOLS", variable);
        let server = builder.start().await;
        let tools = server.mcp().list("tools").await;
        assert_eq!(tools.len(), expected, "{variable}, {file}");
    }
}

/// 003 RF-04 e critério de aceite de 007.
async fn paths_outside_the_skill_do_not_exist(mode: Mode) {
    let outside = Content::new().file("secret.md", "SECRET");
    let content = content()
        .file("resources/secret.md", "SECRET")
        .link("skills/demo/far.md", outside.path().join("secret.md"))
        .link("skills/demo/near.md", "../../resources/secret.md");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        for file in [
            "far.md",
            "near.md",
            "../../resources/secret.md",
            "/etc/hosts",
            "",
        ] {
            let arguments = json!({"name": "demo", "file": file});
            let read = client.call_tool("read_skill", arguments).await;
            let text = format!("{read:?}");
            assert!(!text.contains("SECRET"), "{file}: {text}");
            assert!(read.is_err() || text.contains("isError"), "{file}: {text}");
            let encoded = file.replace("..", "%2e%2e").replace('/', "%2f");
            for path in [file, &encoded] {
                let uri = format!("skill://demo/{path}");
                let error = client.read(&uri).await.unwrap_err();
                assert_eq!(error["code"], client.not_found(), "{uri}: {error}");
            }
        }
    }
}

/// Quais das seis vias publicam a skill `demo`.
async fn ways(client: &mut Client) -> Vec<&'static str> {
    const URI: &str = "skill://demo/SKILL.md";
    let mut ways = Vec::new();
    let list = client.request("skills/list", json!({})).await.unwrap();
    if list["skills"].to_string().contains(URI) {
        ways.push("skills/list");
    }
    let uri = json!({"uri": URI});
    if client.request("skills/get", uri).await.is_ok() {
        ways.push("skills/get");
    }
    if values(&client.list("resources").await, "uri").contains(&URI) {
        ways.push("resources/list");
    }
    if client.read(URI).await.is_ok() {
        ways.push("resources/read");
    }
    // Sem nenhuma skill, as duas tools não existem.
    if let Ok(list) = client.call_tool("list_skills", json!({})).await
        && list["content"][0]["text"].to_string().contains("demo")
    {
        ways.push("list_skills");
    }
    let name = json!({"name": "demo"});
    if let Ok(read) = client.call_tool("read_skill", name).await
        && read["isError"] == false
    {
        ways.push("read_skill");
    }
    ways
}

const EVERY_WAY: [&str; 6] = [
    "skills/list",
    "skills/get",
    "resources/list",
    "resources/read",
    "list_skills",
    "read_skill",
];

/// Espera a skill sair de todas as vias, confere que ela não volta a nenhuma e,
/// depois de `fix`, que volta a todas. `file` é o citado no erro do log.
async fn leaves_and_comes_back(server: &Server, file: &str, fix: impl FnOnce(&Content)) {
    let mut client = Client::Modern(server.mcp());
    eventually("a skill não saiu de todas as vias", async || {
        ways(&mut client).await.is_empty().then_some(())
    })
    .await;
    for _ in 0..5 {
        assert_eq!(ways(&mut client).await, [""; 0]);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let is_error = |event: &Value| event["level"] == "error" && event["file"] == file;
    let logs = server.logs();
    assert_eq!(
        logs.iter().filter(|it| is_error(it)).count(),
        1,
        "{logs:#?}"
    );

    let filter = json!({"resourcesListChanged": true, "toolsListChanged": true});
    let (mut events, _) = server.mcp().listen(json!(1), filter).await;
    fix(server.content());
    let mut methods = Vec::new();
    while methods.len() < 2 {
        let method = events.message().await["method"].to_string();
        if !methods.contains(&method) {
            methods.push(method);
        }
    }
    eventually("a skill não voltou a todas as vias", async || {
        (ways(&mut client).await == EVERY_WAY).then_some(())
    })
    .await;
}

/// RF-13: a outra skill não é afetada.
async fn file_that_keeps_changing_does_not_break_the_list(mode: Mode) {
    let other = "---\nname: other\ndescription: Other.\n---\n";
    let content = content()
        .file("skills/other/SKILL.md", other)
        .file("skills/demo/x.log", vec![b'a'; 8 * 1024 * 1024]);
    let server = mode.fast(content).start().await;
    let folder = match mode {
        Mode::Single => server.content().path().to_owned(),
        Mode::Multi => server.content().path().join(FOLDER),
    };
    let path = folder.join("skills/demo/x.log");
    let mut log = std::fs::File::options().append(true).open(path).unwrap();
    let is_over = Arc::new(AtomicBool::new(false));
    let stop = Arc::clone(&is_over);
    let writer = std::thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            log.write_all(b"x").unwrap();
            std::thread::sleep(Duration::from_micros(500));
        }
    });
    let mut client = Client::Modern(server.mcp());
    let mut uris = async || {
        let list = client.request("skills/list", json!({})).await.unwrap();
        values(list["skills"].as_array().unwrap(), "uri").join(" ")
    };
    for _ in 0..3 {
        assert_eq!(uris().await, "skill://other/SKILL.md");
    }
    let warns = |event: &Value| event["level"] == "warn" && event["file"] == "skills/demo/x.log";
    server.wait_log("x.log", warns).await;
    is_over.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    eventually("a skill não voltou à lista", async || {
        (uris().await == "skill://demo/SKILL.md skill://other/SKILL.md").then_some(())
    })
    .await;
}

/// RF-15.
async fn skill_over_the_limit_leaves_every_way(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let mut client = Client::Modern(server.mcp());
    assert_eq!(ways(&mut client).await, EVERY_WAY);
    let large = "skills/demo/large";
    server.content().write(large, vec![0; 16 * 1024 * 1024]);
    leaves_and_comes_back(&server, "skills/demo", |content| content.remove(large)).await;
}

/// RF-15 e 005 RF-16: só o cabeçalho tinha sido lido, e não há versão anterior
/// inteira para continuar no ar.
async fn skill_broken_before_it_was_read_leaves_every_way(mode: Mode) {
    let server = mode.fast(content()).start().await;
    assert_eq!(server.mcp().list("resources").await.len(), 1);
    let main = "skills/demo/SKILL.md";
    server.content().write(main, "broken");
    leaves_and_comes_back(&server, main, |content| content.write(main, SKILL)).await;
}
