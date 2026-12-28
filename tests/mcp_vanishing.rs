//! Arquivos e pastas apagados e recriados enquanto clientes pedem conteúdo que não
//! está em cache (005 RF-12 e RF-16): apagar ou trocar um arquivo nunca resulta em
//! erro interno, nem tira os outros das listas.
//! verify: content cache protocol

#[macro_use]
mod common;

use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    Content, Server,
    mcp::{Endpoint, values},
};
use serde_json::{Value, json};
use tokio::time::sleep;

mcp_tests! {
    once: [files_that_come_and_go_never_cause_an_internal_error]
}

/// Visitados em rodízio, para que cada um passe do prazo de ociosidade.
const SERVERS: usize = 24;
const TIME: Duration = Duration::from_secs(20);

const SKILL: &str = "---\nname: review\ndescription: Reviews\n---\nbody";
/// O que é apagado e recriado em cada servidor.
const CHANGING: [(&str, &str); 9] = [
    ("INSTRUCTIONS.md", "Use com calma."),
    ("prompts/b.md", "B"),
    ("tools/b.yaml", "command: [echo, b]"),
    ("tools.yaml", "tools: [{name: c, command: [echo, c]}]"),
    ("resources/sub/b.md", "B"),
    ("resources.yaml", "resources: {a.md: {title: First}}"),
    ("skills/review/SKILL.md", SKILL),
    ("skills/review/x.md", "x"),
    ("skills/review/refs/a.md", "a"),
];

fn content() -> Content {
    let mut content = Content::new();
    for index in 0..SERVERS {
        let fixed = [
            ("prompts/a.md", "A"),
            ("tools/a.yaml", "command: [echo, a]"),
            ("resources/a.md", "A"),
            ("resources/z.md", "Z"),
            (
                "skills/other/SKILL.md",
                "---\nname: other\ndescription: Other\n---\nbody",
            ),
        ];
        for (path, text) in fixed.into_iter().chain(CHANGING) {
            content = content.file(&format!("s{index}/{path}"), text);
        }
    }
    content
}

/// Para a thread do teste também quando ele falha.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Apaga e recria um arquivo, sem troca atômica, como o Git. De vez em quando, uma
/// subpasta inteira, ou a pasta do último servidor.
fn change(root: &Path, round: usize) {
    let server = root.join(format!("s{}", round % SERVERS));
    if round % 50 == 7 {
        let gone = root.join(format!("s{}", SERVERS - 1));
        let away = root.join(".away");
        fs::rename(&gone, &away).unwrap();
        std::thread::sleep(Duration::from_millis(5));
        fs::rename(&away, &gone).unwrap();
    }
    for (path, text) in CHANGING {
        let path = server.join(path);
        fs::remove_file(&path).unwrap();
        std::thread::sleep(Duration::from_micros(200));
        fs::write(&path, text).unwrap();
    }
    let folder = server.join("resources/sub");
    fs::remove_dir_all(&folder).unwrap();
    fs::create_dir(&folder).unwrap();
    fs::write(folder.join("b.md"), "B").unwrap();
}

/// Pede tudo de um servidor, a começar por `first`, que encontra o cache vazio.
/// Devolve os erros internos.
async fn visit(server: &Endpoint, first: usize, is_moving: bool) -> Vec<String> {
    let requests = [
        ("prompts/list", json!({}), "prompts", "a"),
        ("tools/list", json!({}), "tools", "a"),
        ("resources/list", json!({}), "resources", "a.md"),
        ("skills/list", json!({}), "", ""),
        ("server/discover", json!({}), "", ""),
        ("prompts/get", json!({"name": "b"}), "", ""),
        (
            "resources/read",
            json!({"uri": "wlm://resources/sub/b.md"}),
            "",
            "",
        ),
        (
            "resources/read",
            json!({"uri": "skill://review/x.md"}),
            "",
            "",
        ),
        (
            "tools/call",
            json!({"name": "list_skills", "arguments": {}}),
            "",
            "",
        ),
        (
            "tools/call",
            json!({"name": "read_skill", "arguments": {"name": "review"}}),
            "",
            "",
        ),
    ];
    let count = requests.len();
    let mut failures = Vec::new();
    for (method, params, kind, fixed) in
        requests.into_iter().cycle().skip(first % count).take(count)
    {
        let reply = server.call(method, params).send().await;
        if reply.status == 404 && is_moving {
            continue;
        }
        let message = reply.message();
        if message["error"]["code"] == -32603 || reply.status.is_server_error() {
            failures.push(format!("{method}: {message}"));
        } else if !fixed.is_empty() && !is_moving {
            let items = message["result"][kind].as_array().unwrap();
            let names = values(items, "name");
            assert!(names.contains(&fixed), "{method}: {names:?}");
        }
    }
    failures
}

async fn files_that_come_and_go_never_cause_an_internal_error() {
    let builder = Server::builder(content())
        .env("WLM_MODE", "multi")
        .env("WLM_REFRESH_INTERVAL", "100ms")
        .env("WLM_IDLE_TIMEOUT", "100ms");
    let server = builder.start().await;
    let stop = Arc::new(AtomicBool::new(false));
    let guard = StopOnDrop(Arc::clone(&stop));
    let root = server.content().path().to_owned();
    let changer = std::thread::spawn(move || {
        let mut round = 0;
        while !stop.load(Ordering::Relaxed) {
            change(&root, round);
            round += 1;
        }
        round
    });
    let started = Instant::now();
    let mut visits = 0;
    let mut failures: BTreeMap<String, usize> = BTreeMap::new();
    while started.elapsed() < TIME {
        for index in 0..SERVERS {
            let endpoint = server.folder(&format!("s{index}"));
            for failure in visit(&endpoint, visits, index == SERVERS - 1).await {
                *failures.entry(failure).or_default() += 1;
            }
            visits += 1;
        }
        sleep(Duration::from_millis(50)).await;
    }
    drop(guard);
    let changes = changer.join().unwrap();
    let is_failure = |it: &&Value| it["event"] == "content_read_failed";
    let logs = server.logs();
    let logged: Vec<_> = logs.iter().filter(is_failure).collect();
    assert!(failures.is_empty(), "{failures:#?} {logged:#?}");
    assert!(logged.is_empty(), "{logged:#?}");
    assert!(visits > 200 && changes > 200, "{visits} {changes}");
    println!("{visits} visitas, {changes} rodadas de mudança");
}
