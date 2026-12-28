//! Mensagens de ponta a ponta, por versão, sobre um servidor em memória.

use std::{
    future::pending,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json, value::to_raw_value};
use sha2::{Digest as _, Sha256};

use super::*;
use crate::content::{
    changes::{Change, ChangeHub},
    memory::{MemoryActive, MemoryServer, MemorySource},
    model::{
        Command, Digest, Environment, Identity, Limits, Param, ParamType, Prompt, PromptArgument,
        PromptInfo, Scalar, SkillInfo, Template, Tool,
    },
    source::{ActiveServer, ContentSource, PART_MAX, ServerHandle},
    uri::ResourceUri,
};

const LEGACY: [Version; 4] = [
    Version::V2024_11_05,
    Version::V2025_03_26,
    Version::V2025_06_18,
    Version::V2025_11_25,
];
const MODERN: Version = Version::V2026_07_28;
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

// --- Apoio -------------------------------------------------------------------

/// Devolve o que recebeu, ou o que o nome da tool pede.
#[derive(Clone, Default)]
struct Echo(Arc<AtomicUsize>);

impl<A: ActiveServer> ToolRunner<A> for Echo {
    async fn run(&self, _: &A, call: ToolCall<'_>) -> Result<ToolOutput, ToolFailed> {
        self.0.fetch_add(1, Ordering::SeqCst);
        match call.tool.name() {
            "stuck" => pending().await,
            "failing" => Ok(ToolOutput::error("exit code 1")),
            "broken" => Err(ToolFailed),
            _ => Ok(ToolOutput::success(format!(
                "{} {}",
                call.command.program, call.arguments
            ))),
        }
    }
}

fn protocol() -> Protocol {
    Protocol::new(RefreshMode::Poll, Duration::from_secs(5))
}

fn tool(name: &str) -> Tool {
    let mut param = Param::new("text", ParamType::One(Scalar::String));
    param.required = true;
    let command = Command {
        program: "echo".into(),
        arguments: Box::new([Template::new("{{text}}")]),
        params: Box::new([param]),
        environment: Environment::None,
        timeout: None,
    };
    Tool::command(name, Some("Echoes \"text\""), command)
}

fn prompt(name: &str, body: &str) -> Prompt {
    let argument = |name: &str, required: bool| PromptArgument {
        name: name.into(),
        description: required.then(|| "A name".into()),
        required,
    };
    let info = PromptInfo {
        name: name.into(),
        description: Some("Greets".into()),
        arguments: Box::new([argument("who", true), argument("extra", false)]),
    };
    Prompt::new(Arc::new(info), Template::new(body)).unwrap()
}

fn skill(name: &str, description: &str) -> SkillInfo {
    let fields = json!({"name": name, "description": description, "metadata": {"a": [1, true]}});
    SkillInfo {
        name: name.into(),
        description: description.into(),
        frontmatter: to_raw_value(&fields).unwrap(),
    }
}

fn server() -> MemoryServer {
    let server = MemoryServer::new("demo");
    server.set_identity(Identity {
        name: "demo".into(),
        title: "Demo \"1\"".into(),
        version: "1.2.3".into(),
    });
    server.set_instructions(Some("Use\nwith care"));
    server.put_prompt(prompt("greet", "Hello, {{who}}!{{extra}}"));
    for name in ["echo", "failing", "broken", "stuck"] {
        server.put_tool(tool(name));
    }
    server.put_resource("a.md", Some("text/markdown"), "# A \"quoted\"\n");
    server.put_resource("b c.bin", None, [0xff, 0x00, 0x01, 0x02]);
    server.describe_resource("a.md", Some("Title A"), Some("About A"));
    server.put_skill(
        skill("review", "Reviews code"),
        &[
            ("SKILL.md", b"---\nname: review\n---\nDo it."),
            ("refs/list.md", b"- one"),
            ("logo.png", &[0x89, 0xff]),
        ],
    );
    server
}

async fn enter(server: &MemoryServer) -> MemoryActive {
    let source = MemorySource::single(server.clone());
    source.open(None).await.unwrap().enter()
}

/// Requisição no formato da versão, com `_meta` na 2026-07-28.
fn body(version: Version, method: &str, mut params: Value) -> Vec<u8> {
    if version.is_stateless() {
        params["_meta"] = json!({META_VERSION: version.as_str(), META_CAPABILITIES: {}});
    }
    let message = json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params});
    serde_json::to_vec(&message).unwrap()
}

/// O que o transporte faria com um corpo cujos cabeçalhos estão corretos.
fn accept(version: Version, body: &[u8]) -> Result<Accepted, Rejection> {
    let incoming = Incoming::parse(body)?;
    if !version.is_stateless() {
        return incoming.with_version(version);
    }
    let message: Value = serde_json::from_slice(body).unwrap_or_default();
    let params = &message["params"];
    let name = params["name"].as_str().or(params["uri"].as_str());
    assert_eq!(
        incoming.route(Some(version.as_str().as_bytes()))?,
        Route::Stateless
    );
    incoming.stateless(&Mirror {
        method: message["method"].as_str().map(str::as_bytes),
        name: name.map(str::as_bytes),
    })
}

async fn text_of<P: crate::content::source::PartReader>(mut reply: Reply<P>) -> (String, usize) {
    let mut bytes = Vec::new();
    let mut parts = 0;
    while let Some(part) = reply.next().await.unwrap() {
        assert!(!part.is_empty());
        bytes.extend(part);
        parts += 1;
    }
    let text = String::from_utf8(bytes).unwrap();
    assert!(!text.contains(['\n', '\r']), "{text}");
    (text, parts)
}

struct Answered {
    status: Status,
    outcome: Outcome,
    message: Value,
}

impl Answered {
    #[track_caller]
    fn result(self) -> Value {
        assert_eq!(self.status, Status::Answered);
        assert_eq!(self.message["id"], 7);
        assert_eq!(self.message["jsonrpc"], "2.0");
        assert!(self.message.get("error").is_none(), "{}", self.message);
        self.message["result"].clone()
    }

    #[track_caller]
    fn code(&self) -> i64 {
        let code = self.message["error"]["code"].as_i64().unwrap();
        assert_eq!(self.outcome, Outcome::Error(code.try_into().unwrap()));
        assert!(self.message["error"]["message"].is_string());
        assert!(self.message.get("result").is_none());
        code
    }
}

async fn send(server: &MemoryServer, version: Version, body: &[u8]) -> Answered {
    let request = match accept(version, body) {
        Ok(Accepted::Request(request)) => request,
        Ok(other) => panic!("not a request: {other:?}"),
        Err(rejection) => {
            return Answered {
                status: rejection.status(),
                outcome: Outcome::Error(rejection.code()),
                message: serde_json::from_slice(&rejection.to_message()).unwrap(),
            };
        }
    };
    let active = enter(server).await;
    let answer = protocol().answer(request, &active, &Echo::default()).await;
    let Answer::Reply(reply) = answer else {
        panic!("not a reply");
    };
    let (status, outcome) = (reply.status(), reply.outcome());
    let (text, _) = text_of(reply).await;
    Answered {
        status,
        outcome,
        message: serde_json::from_str(&text).unwrap(),
    }
}

async fn call(server: &MemoryServer, version: Version, method: &str, params: Value) -> Answered {
    send(server, version, &body(version, method, params)).await
}

/// Resultado de um método, conferindo os campos comuns de 2026-07-28 e a
/// ausência deles nas demais (004 RF-10).
async fn result(server: &MemoryServer, version: Version, method: &str, params: Value) -> Value {
    let mut result = call(server, version, method, params).await.result();
    let fields = result.as_object_mut().unwrap();
    let common = ["resultType", "_meta", "ttlMs", "cacheScope"].map(|name| fields.remove(name));
    if version.is_stateless() {
        let cacheable = !matches!(method, "prompts/get" | "tools/call");
        let identity = json!({"name": "demo", "title": "Demo \"1\"", "version": "1.2.3"});
        assert_eq!(common[0], Some("complete".into()));
        assert_eq!(common[1], Some(json!({ META_SERVER: identity })));
        assert_eq!(common[2], cacheable.then(|| 5000.into()));
        assert_eq!(common[3], cacheable.then(|| "private".into()));
    } else {
        assert_eq!(common, [None, None, None, None]);
    }
    result
}

fn rejected(result: Result<impl std::fmt::Debug, Rejection>) -> (Status, i32, Value) {
    let rejection = result.unwrap_err();
    let message: Value = serde_json::from_slice(&rejection.to_message()).unwrap();
    assert_eq!(message["error"]["code"], rejection.code());
    (rejection.status(), rejection.code(), message)
}

// --- Início e descoberta -----------------------------------------------------

#[tokio::test]
async fn initialize_negotiates_each_version() {
    let server = server();
    for (requested, expected) in [
        ("2024-11-05", Version::V2024_11_05),
        ("2025-03-26", Version::V2025_03_26),
        ("2025-06-18", Version::V2025_06_18),
        ("2025-11-25", Version::V2025_11_25),
        ("2026-07-28", Version::V2025_11_25),
        ("1.0", Version::V2025_11_25),
    ] {
        let params = json!({"protocolVersion": requested, "capabilities": {}, "clientInfo": {}});
        let body = body(Version::ASSUMED, "initialize", params);
        let incoming = Incoming::parse(&body).unwrap();
        // O cabeçalho não interfere no início de uma sessão.
        for header in [None, Some("2026-07-28"), Some("x")] {
            let route = incoming.route(header.map(str::as_bytes));
            assert_eq!(route.unwrap(), Route::Initialize);
        }
        let Ok(Accepted::Request(request)) = incoming.with_version(Version::ASSUMED) else {
            panic!("refused");
        };
        assert!(request.is_initialize());
        assert_eq!(request.version(), expected);

        let result = send(&server, Version::ASSUMED, &body).await.result();
        let mut info = json!({"name": "demo", "title": "Demo \"1\"", "version": "1.2.3"});
        if !expected.has_titles() {
            info.as_object_mut().unwrap().remove("title");
        }
        let expected = json!({
            "protocolVersion": expected.as_str(),
            "capabilities": {
                "tools": {"listChanged": true},
                "prompts": {"listChanged": true},
                "resources": {"listChanged": true},
            },
            "serverInfo": info,
            "instructions": "Use\nwith care",
        });
        assert_eq!(result, expected);
    }
}

#[tokio::test]
async fn discover_describes_the_server() {
    let server = server();
    let expected = json!({
        "supportedVersions": ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"],
        "capabilities": {
            "tools": {"listChanged": true},
            "prompts": {"listChanged": true},
            "resources": {"listChanged": true, "subscribe": true},
            "extensions": {"io.modelcontextprotocol/skills": {}},
        },
        "instructions": "Use\nwith care",
    });
    let found = result(&server, MODERN, "server/discover", json!({})).await;
    assert_eq!(found, expected);
}

#[tokio::test]
async fn instructions_are_omitted_when_absent_and_streamed_when_large() {
    let server = server();
    let initialize = json!({"protocolVersion": "2025-11-25"});
    for (version, method, params) in [
        (MODERN, "server/discover", json!({})),
        (Version::V2025_11_25, "initialize", initialize),
    ] {
        server.set_instructions(None);
        let found = result(&server, version, method, params.clone()).await;
        assert!(found.get("instructions").is_none());

        let text = "é\"".repeat(PART_MAX);
        server.set_instructions(Some(&text));
        let found = result(&server, version, method, params).await;
        assert_eq!(found["instructions"], *text);
    }
}

#[tokio::test]
async fn each_version_has_its_own_methods() {
    let server = server();
    for version in Version::ALL {
        let removed: &[&str] = if version.is_stateless() {
            &[
                "initialize",
                "ping",
                "logging/setLevel",
                "resources/subscribe",
                "unknown/method",
            ]
        } else {
            &[
                "server/discover",
                "skills/list",
                "skills/get",
                "subscriptions/listen",
                "resources/subscribe",
                "logging/setLevel",
                "completion/complete",
            ]
        };
        for method in removed {
            let answer = call(&server, version, method, json!({"uri": "x"})).await;
            assert_eq!(answer.code(), -32601, "{version:?} {method}");
            assert_eq!(answer.message["id"], 7);
            let status = if version.is_stateless() {
                Status::UnknownMethod
            } else {
                Status::Answered
            };
            assert_eq!(answer.status, status);
        }
    }
    for version in LEGACY {
        assert_eq!(result(&server, version, "ping", json!({})).await, json!({}));
    }
}

#[test]
fn the_ttl_follows_the_refresh_interval() {
    let interval = Duration::from_secs(7);
    assert_eq!(Protocol::new(RefreshMode::Poll, interval).ttl_ms, 7000);
    assert_eq!(Protocol::new(RefreshMode::Watch, interval).ttl_ms, 7000);
    assert_eq!(Protocol::new(RefreshMode::Off, interval).ttl_ms, 30_000);
}

// --- Listas ------------------------------------------------------------------

#[tokio::test]
async fn lists_have_the_fields_of_each_version() {
    let server = server();
    for version in Version::ALL {
        let tools = result(&server, version, "tools/list", json!({})).await;
        let names = Vec::from_iter(
            tools["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|it| &it["name"]),
        );
        let expected = [
            "broken",
            "echo",
            "failing",
            "list_skills",
            "read_skill",
            "stuck",
        ];
        assert_eq!(names, expected);
        assert_eq!(
            tools["tools"][1],
            json!({
                "name": "echo",
                "description": "Echoes \"text\"",
                "inputSchema": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false,
                },
            })
        );

        let prompts = result(&server, version, "prompts/list", json!({})).await;
        let arguments = json!([
            {"name": "who", "description": "A name", "required": true},
            {"name": "extra", "required": false},
        ]);
        let expected = json!({"name": "greet", "description": "Greets", "arguments": arguments});
        assert_eq!(prompts, json!({ "prompts": [expected] }));

        let resources = result(&server, version, "resources/list", json!({})).await;
        let mut first = json!({
            "uri": "wlm://resources/a.md",
            "name": "a.md",
            "title": "Title A",
            "description": "About A",
            "mimeType": "text/markdown",
        });
        if !version.has_titles() {
            first.as_object_mut().unwrap().remove("title");
        }
        let skill = json!({
            "uri": "skill://review/SKILL.md",
            "name": "review",
            "description": "Reviews code",
            "mimeType": "text/markdown",
        });
        let second = json!({"uri": "wlm://resources/b%20c.bin", "name": "b c.bin"});
        assert_eq!(resources, json!({"resources": [skill, first, second]}));

        let templates = result(&server, version, "resources/templates/list", json!({})).await;
        assert_eq!(templates, json!({"resourceTemplates": []}));
    }
}

/// Percorre todas as páginas e devolve a chave dos itens e o total de páginas.
async fn walk(server: &MemoryServer, method: &str, list: &str, key: &str) -> (Vec<String>, usize) {
    let mut keys = Vec::new();
    let mut params = json!({});
    for page in 1.. {
        let found = result(server, MODERN, method, params).await;
        for item in found[list].as_array().unwrap() {
            keys.push(item[key].as_str().unwrap().to_owned());
        }
        match found.get("nextCursor") {
            Some(cursor) => params = json!({ "cursor": cursor }),
            None => return (keys, page),
        }
    }
    unreachable!()
}

#[tokio::test]
async fn pagination_delivers_every_item_once() {
    let server = MemoryServer::new("demo");
    server.set_identity(Identity {
        name: "demo".into(),
        title: "Demo \"1\"".into(),
        version: "1.2.3".into(),
    });
    let names = Vec::from_iter((0..250).map(|index| format!("item-{index:03}")));
    for name in &names {
        server.put_tool(tool(name));
        server.put_prompt(prompt(name, "x"));
        server.put_resource(name, None, "x");
    }
    for (method, list) in [("tools/list", "tools"), ("prompts/list", "prompts")] {
        assert_eq!(
            walk(&server, method, list, "name").await,
            (names.clone(), 3)
        );
    }
    let resources = walk(&server, "resources/list", "resources", "name").await;
    assert_eq!(resources, (names.clone(), 3));

    // Um total múltiplo do tamanho da página não gera uma página vazia.
    for name in &names[200..] {
        server.remove_prompt(name);
    }
    let prompts = walk(&server, "prompts/list", "prompts", "name").await;
    assert_eq!(prompts, (names[..200].to_vec(), 2));
}

#[tokio::test]
async fn large_items_make_shorter_pages() {
    let server = server();
    let long = "x".repeat(1000);
    for index in 0..150 {
        let info = skill(&format!("skill-{index:03}"), &long);
        server.put_skill(info, &[("SKILL.md", b"x")]);
    }
    let (names, pages) = walk(&server, "skills/list", "skills", "uri").await;
    assert_eq!(names.len(), 151);
    assert!(names.is_sorted_by(|a, b| a < b));
    assert!((3..10).contains(&pages), "{pages}");
}

#[tokio::test]
async fn foreign_cursors_are_refused() {
    let server = server();
    for method in [
        "tools/list",
        "prompts/list",
        "resources/list",
        "resources/templates/list",
        "skills/list",
    ] {
        for cursor in [json!("not a key!"), json!(""), json!(5)] {
            let answer = call(&server, MODERN, method, json!({ "cursor": cursor })).await;
            assert_eq!(answer.code(), -32602, "{method} {cursor}");
        }
    }
}

/// 006 RF-07. Em `prompts/get`, `null` equivale à ausência.
#[tokio::test]
async fn null_arguments_are_refused_only_in_tool_calls() {
    let server = server();
    for version in Version::ALL {
        let params = |name: &str| json!({"name": name, "arguments": null});
        let answer = call(&server, version, "tools/call", params("echo")).await;
        assert_eq!(answer.code(), -32602);
        assert_eq!(answer.status, Status::Answered);
        let answer = call(&server, version, "prompts/get", params("greet")).await;
        let message = &answer.message["error"]["message"];
        assert_eq!(message, "Missing required argument: who");
    }
}

// --- Prompts -----------------------------------------------------------------

#[tokio::test]
async fn prompts_are_rendered() {
    let server = server();
    for version in Version::ALL {
        // `{{who}}` no valor não é interpretado; argumento a mais é ignorado.
        let arguments = json!({"who": "\"{{who}}\"\n", "other": [1]});
        let params = json!({"name": "greet", "arguments": arguments});
        let found = result(&server, version, "prompts/get", params).await;
        let content = json!({"type": "text", "text": "Hello, \"{{who}}\"\n!"});
        let messages = json!([{"role": "user", "content": content}]);
        let expected = json!({"description": "Greets", "messages": messages});
        assert_eq!(found, expected);
    }
}

#[tokio::test]
async fn prompt_errors_are_invalid_params() {
    let server = server();
    for version in [MODERN, Version::V2025_03_26] {
        for params in [
            json!({"name": "unknown"}),
            json!({"name": "greet"}),
            json!({"name": "greet", "arguments": {"extra": "x"}}),
            json!({"name": "greet", "arguments": {"who": 5}}),
            json!({"name": "greet", "arguments": {"who": null}}),
            json!({"name": "greet", "arguments": ["x"]}),
            json!({"name": 5}),
            json!({}),
        ] {
            let answer = call(&server, version, "prompts/get", params.clone()).await;
            assert_eq!(answer.code(), -32602, "{params}");
            assert_eq!(answer.status, Status::Answered);
        }
    }
    let answer = call(&server, MODERN, "prompts/get", json!({"name": "greet"})).await;
    let message = &answer.message["error"]["message"];
    assert_eq!(message, "Missing required argument: who");
}

// --- Resources ---------------------------------------------------------------

#[tokio::test]
async fn resources_are_text_or_base64() {
    let server = server();
    for version in Version::ALL {
        for (uri, mime_type, field, content) in [
            (
                "wlm://resources/a.md",
                "text/markdown",
                "text",
                "# A \"quoted\"\n",
            ),
            (
                "wlm://resources/b%20c.bin",
                "application/octet-stream",
                "blob",
                "/wABAg==",
            ),
            ("skill://review/refs/list.md", "text/plain", "text", "- one"),
            // Outra grafia da mesma URI volta como foi pedida.
            (
                "wlm://resources/%61.md",
                "text/markdown",
                "text",
                "# A \"quoted\"\n",
            ),
        ] {
            let found = result(&server, version, "resources/read", json!({"uri": uri})).await;
            let expected = json!({"uri": uri, "mimeType": mime_type, field: content});
            assert_eq!(found, json!({ "contents": [expected] }));
        }
    }
}

#[tokio::test]
async fn missing_resources_have_the_code_of_the_version() {
    let server = server();
    for version in Version::ALL {
        for uri in [
            "wlm://resources/none",
            "wlm://resources/../server.json",
            "test://\"x\"",
        ] {
            let answer = call(&server, version, "resources/read", json!({"uri": uri})).await;
            let code = if version.is_stateless() {
                -32602
            } else {
                -32002
            };
            assert_eq!(answer.code(), code);
            assert_eq!(answer.message["error"]["data"], json!({ "uri": uri }));
        }
    }
}

#[tokio::test]
async fn large_resources_come_in_parts_and_intact() {
    let server = server();
    let text = "linha \"é\"\t\\ 🦀\n".repeat(20_000);
    let bytes = Vec::from_iter((0..500_000_u32).map(|it| (it % 251) as u8 | 0x80));
    // Primeiro do cache; depois, como um arquivo que não cabe nele.
    for max_file in [usize::MAX, 1000] {
        server.set_max_file(max_file);
        server.put_resource("big.txt", None, &text);
        server.put_resource("big.bin", None, &bytes);
        for name in ["big.txt", "big.bin"] {
            let params = json!({"uri": format!("wlm://resources/{name}")});
            let body = body(MODERN, "resources/read", params);
            let Ok(Accepted::Request(request)) = accept(MODERN, &body) else {
                panic!("refused");
            };
            let active = enter(&server).await;
            let answer = protocol().answer(request, &active, &NoProcesses).await;
            let Answer::Reply(reply) = answer else {
                panic!("not a reply");
            };
            let mut reply = reply.whole().unwrap_err();
            drop(active);
            let mut out = Vec::new();
            while let Some(part) = reply.next().await.unwrap() {
                assert!(part.len() <= PART_MAX * 2, "{}", part.len());
                out.extend(part);
            }
            let message: Value = serde_json::from_slice(&out).unwrap();
            let content = &message["result"]["contents"][0];
            if name == "big.txt" {
                assert_eq!(content["text"], *text);
            } else {
                let decoded = STANDARD.decode(content["blob"].as_str().unwrap());
                assert_eq!(decoded.unwrap(), bytes);
            }
        }
    }
    assert_eq!(server.uses(), 0);
}

#[tokio::test]
async fn a_read_failure_in_the_middle_interrupts_the_reply() {
    let server = server();
    server.set_max_file(1000);
    server.put_resource("big.txt", None, "x".repeat(100_000));
    let body = body(
        MODERN,
        "resources/read",
        json!({"uri": "wlm://resources/big.txt"}),
    );
    let Ok(Accepted::Request(request)) = accept(MODERN, &body) else {
        panic!("refused");
    };
    let active = enter(&server).await;
    let answer = protocol().answer(request, &active, &NoProcesses).await;
    let Answer::Reply(mut reply) = answer else {
        panic!("not a reply");
    };
    assert!(reply.next().await.unwrap().is_some());
    assert!(reply.next().await.unwrap().is_some());
    server.set_failing(true);
    assert!(reply.next().await.is_err());
}

#[tokio::test]
async fn load_failures_are_internal_errors_and_not_empty_lists() {
    let server = server();
    server.set_failing(true);
    for (method, params) in [
        ("server/discover", json!({})),
        ("tools/list", json!({})),
        ("prompts/list", json!({})),
        ("resources/list", json!({})),
        ("skills/list", json!({})),
        ("skills/get", json!({"uri": "skill://review/SKILL.md"})),
        ("resources/read", json!({"uri": "wlm://resources/a.md"})),
        ("prompts/get", json!({"name": "greet"})),
        ("tools/call", json!({"name": "echo"})),
    ] {
        let answer = call(&server, MODERN, method, params).await;
        assert_eq!(answer.code(), -32603, "{method}");
        assert_eq!(answer.status, Status::Answered);
    }
}

// --- Skills ------------------------------------------------------------------

#[tokio::test]
async fn skills_are_listed_with_digests_that_match_the_files() {
    let server = server();
    let list = result(&server, MODERN, "skills/list", json!({})).await;
    let uri = json!({"uri": "skill://review/SKILL.md"});
    let one = result(&server, MODERN, "skills/get", uri).await;
    assert_eq!(list["skills"], json!([one["skill"]]));

    let entry = &one["skill"];
    assert_eq!(entry["uri"], "skill://review/SKILL.md");
    assert_eq!(
        entry["frontmatter"],
        json!({"name": "review", "description": "Reviews code", "metadata": {"a": [1, true]}})
    );
    let files = entry["resources"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    for file in files {
        let params = json!({"uri": file["uri"]});
        let read = result(&server, MODERN, "resources/read", params).await;
        let content = &read["contents"][0];
        let bytes = match content["text"].as_str() {
            Some(text) => text.as_bytes().to_vec(),
            None => STANDARD.decode(content["blob"].as_str().unwrap()).unwrap(),
        };
        assert_eq!(file["size"], bytes.len());
        let digest = Digest(Sha256::digest(&bytes).into());
        assert_eq!(file["digest"], digest.to_string());
    }
}

#[tokio::test]
async fn unknown_skills_are_invalid_params() {
    let server = server();
    for uri in [
        "skill://none/SKILL.md",
        "skill://review/refs/list.md",
        "wlm://resources/a.md",
        "x",
    ] {
        let answer = call(&server, MODERN, "skills/get", json!({"uri": uri})).await;
        assert_eq!(answer.code(), -32602, "{uri}");
    }
}

// --- Tools -------------------------------------------------------------------

fn output(result: &Value) -> (&str, bool) {
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "text");
    (
        content[0]["text"].as_str().unwrap(),
        result["isError"].as_bool().unwrap(),
    )
}

#[tokio::test]
async fn user_tools_go_to_the_runner() {
    let server = server();
    for version in Version::ALL {
        let params = json!({"name": "echo", "arguments": {"text": "a\"b"}});
        let found = result(&server, version, "tools/call", params).await;
        assert_eq!(output(&found), (r#"echo {"text":"a\"b"}"#, false));

        let found = result(&server, version, "tools/call", json!({"name": "echo"})).await;
        assert_eq!(output(&found), ("echo {}", false));

        let answer = call(&server, version, "tools/call", json!({"name": "failing"})).await;
        assert_eq!(answer.outcome, Outcome::ToolError);
        assert_eq!(output(&answer.result()), ("exit code 1", true));

        let answer = call(&server, version, "tools/call", json!({"name": "broken"})).await;
        assert_eq!(answer.code(), -32603);
        let answer = call(&server, version, "tools/call", json!({"name": "none"})).await;
        assert_eq!(answer.code(), -32602);
        let params = json!({"name": "echo", "arguments": [1]});
        let answer = call(&server, version, "tools/call", params).await;
        assert_eq!(answer.code(), -32602);
    }
}

#[tokio::test]
async fn skill_tools_list_and_read_without_the_extension() {
    let server = server();
    for version in Version::ALL {
        let use_tool = async |name: &str, arguments: Value| {
            let params = json!({"name": name, "arguments": arguments});
            let found = result(&server, version, "tools/call", params).await;
            let (text, is_error) = output(&found);
            (text.to_owned(), is_error)
        };
        let (text, is_error) = use_tool("list_skills", json!({})).await;
        assert_eq!((&*text, is_error), ("- review: Reviews code\n", false));
        let (text, is_error) = use_tool("read_skill", json!({"name": "review"})).await;
        assert_eq!(
            (&*text, is_error),
            ("---\nname: review\n---\nDo it.", false)
        );
        let arguments = json!({"name": "review", "file": "refs/list.md"});
        let (text, is_error) = use_tool("read_skill", arguments).await;
        assert_eq!((&*text, is_error), ("- one", false));

        for arguments in [
            json!({}),
            json!({"name": "none"}),
            json!({"name": "review", "file": "none"}),
            json!({"name": "review", "file": "../../server.json"}),
            json!({"name": "..", "file": "server.json"}),
            json!({"name": "review", "file": "logo.png"}),
            json!({"name": "review", "path": "SKILL.md"}),
            json!({"name": 1}),
        ] {
            let (_, is_error) = use_tool("read_skill", arguments.clone()).await;
            assert!(is_error, "{arguments}");
        }
        assert!(use_tool("list_skills", json!({"x": 1})).await.1);
    }
}

#[tokio::test]
async fn skill_tools_respect_the_output_limit() {
    let server = server();
    let text = "é".repeat(PART_MAX);
    server.put_skill(skill("long", "Long"), &[("SKILL.md", text.as_bytes())]);
    let limit = PART_MAX + 5;
    server.set_limits(Limits {
        tool_timeout: Duration::from_secs(1),
        tool_max_output: limit as u64,
    });
    let expected = format!(
        "{}\n[output truncated at {limit} bytes]",
        &text[..limit - 1]
    );
    for max_file in [usize::MAX, 1000] {
        server.set_max_file(max_file);
        let params = json!({"name": "read_skill", "arguments": {"name": "long"}});
        let found = result(&server, MODERN, "tools/call", params).await;
        assert_eq!(output(&found), (&*expected, false));
    }

    server.set_limits(Limits {
        tool_timeout: Duration::from_secs(1),
        tool_max_output: 15,
    });
    let found = result(
        &server,
        MODERN,
        "tools/call",
        json!({"name": "list_skills"}),
    )
    .await;
    let expected = "- long: Long\n\n[output truncated at 15 bytes]";
    assert_eq!(output(&found), (expected, false));
}

/// Devolve o texto guardado, com a folga que ele tiver.
struct Says(Mutex<Option<String>>);

impl<A: ActiveServer> ToolRunner<A> for Says {
    async fn run(&self, _: &A, _: ToolCall<'_>) -> Result<ToolOutput, ToolFailed> {
        let text = self.0.lock().unwrap().take().unwrap();
        Ok(ToolOutput {
            text,
            is_error: true,
        })
    }
}

/// 004 RF-29: com o pior identificador e o pior texto, a resposta cabe no espaço
/// reservado para ela, e os escapes não mudam o que chega.
#[tokio::test]
async fn no_tool_reply_is_larger_than_announced() {
    let server = server();
    let active = enter(&server).await;
    let id = "\u{1}".repeat(1024);
    let request = json!({
        "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "echo"},
    });
    let request = serde_json::to_vec(&request).unwrap();
    for size in [0, 1024, PART_MAX, PART_MAX + 1, 6 * PART_MAX, 200 * 1024] {
        for piece in ["x", "\"", "\u{1}", "é"] {
            let mut text = String::with_capacity(2 * size);
            text.push_str(&piece.repeat(size / piece.len()));
            let says = Says(Mutex::new(Some(text.clone())));
            let Ok(Accepted::Request(request)) = accept(Version::V2025_11_25, &request) else {
                panic!("not a request");
            };
            let answer = protocol().answer(request, &active, &says).await;
            let Answer::Reply(mut reply) = answer else {
                panic!("not a reply");
            };
            reply.trim();
            let (held, max) = (reply.size(), max_tool_reply(size));
            assert!(held >= text.len(), "{size} {piece:?}: {held}");
            assert!(held <= max, "{size} {piece:?}: {held} > {max}");
            let message: Value = serde_json::from_str(&text_of(reply).await.0).unwrap();
            assert_eq!(message["id"], id);
            assert_eq!(output(&message["result"]), (&*text, true));
        }
    }
}

// --- Versão e campos repetidos fora do corpo ---------------------------------

fn discover(meta: &Value) -> Vec<u8> {
    let message = json!({
        "jsonrpc": "2.0", "id": 7, "method": "server/discover", "params": {"_meta": meta},
    });
    serde_json::to_vec(&message).unwrap()
}

#[test]
fn the_version_comes_from_the_header_the_body_or_the_session() {
    let route = |header: Option<&str>, version: Option<&str>| {
        let mut meta = json!({META_CAPABILITIES: {}});
        if let Some(version) = version {
            meta[META_VERSION] = version.into();
        }
        let body = discover(&meta);
        let route = Incoming::parse(&body)
            .unwrap()
            .route(header.map(str::as_bytes));
        route.map_err(|rejection| {
            assert_eq!(rejection.status(), Status::Malformed);
            rejection.code()
        })
    };
    let session = |version| Ok(Route::Session(version));
    let (new, old) = (Some("2026-07-28"), Some("2025-11-25"));
    assert_eq!(route(new, new), Ok(Route::Stateless));
    // A falta em `_meta` é outro erro, que `stateless` acusa.
    assert_eq!(route(new, None), Ok(Route::Stateless));
    assert_eq!(route(old, None), session(Some(Version::V2025_11_25)));
    assert_eq!(route(old, old), session(Some(Version::V2025_11_25)));
    assert_eq!(route(None, old), session(Some(Version::V2025_11_25)));
    assert_eq!(route(None, None), session(None));

    assert_eq!(route(None, new), Err(HEADER_MISMATCH));
    assert_eq!(route(old, new), Err(HEADER_MISMATCH));
    assert_eq!(route(new, old), Err(HEADER_MISMATCH));
    assert_eq!(route(new, Some("v999")), Err(HEADER_MISMATCH));
    assert_eq!(route(Some("v999"), Some("v999")), Err(UNSUPPORTED_VERSION));
    assert_eq!(route(Some("v999"), None), Err(UNSUPPORTED_VERSION));
}

#[test]
fn the_unsupported_version_error_lists_the_supported_ones() {
    let body = discover(&json!({META_VERSION: "v\"9", META_CAPABILITIES: {}}));
    let route = Incoming::parse(&body).unwrap().route(Some(b"v\"9"));
    let (status, code, message) = rejected(route);
    assert_eq!((status, code), (Status::Malformed, -32022));
    let supported = ["2026-07-28", "2025-11-25", "2025-06-18", "2025-03-26"];
    let expected = json!({"supported": supported, "requested": "v\"9"});
    assert_eq!(message["error"]["data"], expected);
    assert_eq!(message["id"], 7);
}

#[test]
fn incomplete_request_metadata_is_invalid() {
    let version = MODERN.as_str();
    let mut bodies = vec![
        br#"{"jsonrpc":"2.0","id":7,"method":"server/discover"}"#.to_vec(),
        br#"{"jsonrpc":"2.0","id":7,"method":"server/discover","params":{}}"#.to_vec(),
    ];
    for meta in [
        json!({}),
        json!(5),
        json!({META_CAPABILITIES: {}}),
        json!({META_VERSION: version}),
        json!({META_VERSION: version, META_CAPABILITIES: []}),
        json!({META_VERSION: version, META_CAPABILITIES: null}),
        json!({META_VERSION: 5, META_CAPABILITIES: {}}),
    ] {
        bodies.push(discover(&meta));
    }
    for body in bodies {
        let (status, code, message) = rejected(accept(MODERN, &body));
        assert_eq!((status, code), (Status::Malformed, -32602));
        assert_eq!(message["id"], 7);
    }
}

#[test]
fn the_mirrored_fields_must_match_the_body() {
    let check = |method: &str, params: Value, header: Option<&str>, name: Option<&[u8]>| {
        let body = body(MODERN, method, params);
        let mirror = Mirror {
            method: header.map(str::as_bytes),
            name,
        };
        let accepted = Incoming::parse(&body).unwrap().stateless(&mirror);
        accepted.map(|_| ()).map_err(|it| (it.status(), it.code()))
    };
    let mismatch = Err((Status::Malformed, HEADER_MISMATCH));

    assert_eq!(
        check("tools/list", json!({}), Some("tools/list"), None),
        Ok(())
    );
    for header in [None, Some("prompts/list"), Some("TOOLS/LIST")] {
        assert_eq!(check("tools/list", json!({}), header, None), mismatch);
    }
    for (method, field) in [
        ("tools/call", "name"),
        ("prompts/get", "name"),
        ("resources/read", "uri"),
    ] {
        let send = |value: &str, name: Option<&[u8]>| {
            check(method, json!({ field: value }), Some(method), name)
        };
        assert_eq!(send("abc", Some(b"abc")), Ok(()));
        assert_eq!(send("abc", Some(b"=?base64?YWJj?=")), Ok(()));
        assert_eq!(send("é", Some(b"=?base64?w6k=?=")), Ok(()));
        for name in [
            None,
            Some(&b"ABC"[..]),
            Some(b"abcd"),
            Some(b""),
            Some(b"=?base64?YWJk?="),
            Some(b"=?base64?!?="),
            Some(b"=?BASE64?YWJj?="),
        ] {
            assert_eq!(send("abc", name), mismatch, "{name:?}");
        }
        // Fora do ASCII visível, só codificado.
        assert_eq!(send("é", Some("é".as_bytes())), mismatch);
        // Um valor com cara de codificado precisa vir codificado.
        let literal = "=?base64?YWJj?=";
        assert_eq!(send(literal, Some(literal.as_bytes())), mismatch);
    }
}

// --- JSON-RPC ----------------------------------------------------------------

#[test]
fn malformed_bodies_have_the_right_code() {
    for (body, code, id) in [
        ("", -32700, None),
        ("{", -32700, None),
        ("nope", -32700, None),
        ("[1,", -32700, None),
        (
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"} x"#,
            -32700,
            None,
        ),
        ("5", -32600, None),
        ("null", -32600, None),
        ("[]", -32600, None),
        ("{}", -32600, None),
        (
            r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#,
            -32600,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#,
            -32600,
            None,
        ),
        (
            r#"{"jsonrpc":"2.0","id":1,"id":2,"method":"ping"}"#,
            -32600,
            None,
        ),
        (r#"{"id":"a","method":"ping"}"#, -32600, Some(json!("a"))),
        (
            r#"{"jsonrpc":"1.0","id":"1","method":"ping"}"#,
            -32600,
            Some(json!("1")),
        ),
        (r#"{"jsonrpc":"2.0","id":3}"#, -32600, Some(json!(3))),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":5}"#,
            -32600,
            Some(json!(3)),
        ),
        (
            r#"{"jsonrpc":"2.0","id":3,"method":"ping","params":[]}"#,
            -32600,
            Some(json!(3)),
        ),
    ] {
        let (status, found, message) = rejected(Incoming::parse(body.as_bytes()));
        assert_eq!((status, found), (Status::Malformed, code), "{body}");
        assert_eq!(message.get("id"), id.as_ref(), "{body}");
    }
    assert_eq!(rejected(Incoming::parse(b"\"\xff\"")).1, -32700);
}

#[tokio::test]
async fn the_id_returns_with_its_type() {
    let server = server();
    for id in [
        "0",
        "-5",
        "18446744073709551616",
        r#""7""#,
        r#""a\n\"é""#,
        r#""""#,
    ] {
        for method in ["ping", "unknown"] {
            let body = format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}"}}"#);
            let answer = send(&server, Version::V2025_11_25, body.as_bytes()).await;
            let expected: Value = serde_json::from_str(id).unwrap();
            assert_eq!(answer.message["id"], expected);
        }
    }
}

#[test]
fn notifications_and_responses_have_no_reply() {
    let cancelled = |id: Value| {
        let params = json!({"requestId": id, "reason": "x"});
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params})
    };
    let accepted = |version, message: &Value| {
        let body = serde_json::to_vec(message).unwrap();
        match accept(version, &body) {
            Ok(Accepted::Nothing { cancelled }) => Ok(cancelled),
            Ok(other) => panic!("{other:?}"),
            Err(rejection) => Err(rejection.code()),
        }
    };
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let unknown = json!({"jsonrpc": "2.0", "method": "notifications/unknown", "params": {}});
    let response = json!({"jsonrpc": "2.0", "id": 1, "result": {}});
    let error = json!({"jsonrpc": "2.0", "error": {"code": 1, "message": "x"}});
    for version in LEGACY {
        for message in [&initialized, &unknown, &response, &error] {
            assert_eq!(accepted(version, message), Ok(vec![]));
        }
        let id = RequestId::Number("5".into());
        assert_eq!(accepted(version, &cancelled(json!(5))), Ok(vec![id]));
        let id = RequestId::Text("5".into());
        assert_eq!(accepted(version, &cancelled(json!("5"))), Ok(vec![id]));
        // Malformada: ignorada.
        assert_eq!(accepted(version, &cancelled(json!([]))), Ok(vec![]));
    }
    // Em 2026-07-28, só o fim da conexão cancela, e respostas não existem.
    assert_eq!(accepted(MODERN, &initialized), Ok(vec![]));
    assert_eq!(accepted(MODERN, &cancelled(json!(5))), Ok(vec![]));
    assert_eq!(accepted(MODERN, &response), Err(INVALID_REQUEST));
}

#[test]
fn hostile_nesting_and_sizes_do_not_overflow() {
    // Uma recursão por nível já estouraria a pilha com folga.
    const SIZE: usize = 256 * 1024;
    let deep = "[".repeat(SIZE / 2) + &"]".repeat(SIZE / 2);
    let deep_object = "{\"a\":".repeat(SIZE / 6) + "1" + &"}".repeat(SIZE / 6);
    let mut bodies = vec![
        "[".repeat(SIZE),
        "{\"a\":".repeat(SIZE / 5),
        deep.clone(),
        deep_object.clone(),
        "[{}".to_owned() + &",{}".repeat(SIZE / 3) + "]",
        "\"".to_owned() + &"\\u0000".repeat(SIZE / 6) + "\"",
        "9".repeat(SIZE),
    ];
    for value in [&deep, &deep_object, &"9".repeat(SIZE)] {
        for field in ["id", "jsonrpc", "method", "params", "other"] {
            bodies.push(format!(
                r#"{{"jsonrpc":"2.0","id":1,"method":"tools/call","{field}":{value}}}"#
            ));
        }
        for field in [
            "_meta",
            "name",
            "uri",
            "cursor",
            "arguments",
            "notifications",
        ] {
            for method in [
                "tools/call",
                "prompts/get",
                "tools/list",
                "subscriptions/listen",
            ] {
                bodies.push(format!(
                    r#"{{"jsonrpc":"2.0","id":1,"method":"{method}","params":{{"{field}":{value}}}}}"#
                ));
            }
        }
    }
    for body in bodies {
        let Ok(incoming) = Incoming::parse(body.as_bytes()) else {
            continue;
        };
        let _ = incoming.route(None);
        let _ = incoming.with_version(Version::V2025_03_26);
        let incoming = Incoming::parse(body.as_bytes()).unwrap();
        let _ = incoming.stateless(&Mirror::default());
    }
}

/// Corpos válidos com bytes trocados, tirados ou repetidos. O resultado não
/// importa: só não pode haver panic, e a resposta deve ser JSON.
#[tokio::test]
async fn mutated_bodies_never_panic() {
    let server = server();
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut random = |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        usize::try_from(seed % limit as u64).unwrap()
    };
    let samples = [
        ("tools/list", json!({"cursor": "echo"})),
        (
            "resources/read",
            json!({"uri": "wlm://resources/b%20c.bin"}),
        ),
        (
            "prompts/get",
            json!({"name": "greet", "arguments": {"who": "é\n"}}),
        ),
        (
            "tools/call",
            json!({"name": "read_skill", "arguments": {"name": "review"}}),
        ),
        ("skills/get", json!({"uri": "skill://review/SKILL.md"})),
        (
            "subscriptions/listen",
            json!({"notifications": {"resourceSubscriptions": ["wlm://resources/a.md"]}}),
        ),
    ];
    let active = enter(&server).await;
    for round in 0..20_000 {
        let (method, params) = &samples[round % samples.len()];
        let version = Version::ALL[random(5)];
        let mut body = body(version, method, params.clone());
        for _ in 0..=random(3) {
            let index = random(body.len());
            match random(3) {
                0 => body[index] = b"{}[]\",:\\0e-u\x00\xff"[random(14)],
                1 => drop(body.remove(index)),
                _ => body.insert(index, body[random(body.len())]),
            }
        }
        let Ok(incoming) = Incoming::parse(&body) else {
            continue;
        };
        let _ = incoming.route(Some(version.as_str().as_bytes()));
        let Ok(Accepted::Request(request)) = incoming.with_version(version) else {
            continue;
        };
        if let Answer::Reply(reply) = protocol().answer(request, &active, &NoProcesses).await {
            let (text, _) = text_of(reply).await;
            serde_json::from_str::<Value>(&text).unwrap();
        }
    }
}

// --- Lotes -------------------------------------------------------------------

fn batch_body(messages: &[Value]) -> Vec<u8> {
    serde_json::to_vec(messages).unwrap()
}

fn ping(id: usize) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "ping"})
}

async fn run_batch(server: &MemoryServer, messages: &[Value], calls: Calls) -> (Value, String) {
    let Ok(Accepted::Batch(batch)) = accept(Version::V2025_03_26, &batch_body(messages)) else {
        panic!("not a batch");
    };
    let log = Arc::new(Mutex::new(String::new()));
    let observed = Arc::clone(&log);
    let mut reply = BatchReply::new(
        protocol(),
        batch,
        enter(server).await,
        Echo::default(),
        (calls, 1),
        move |it| {
            let line = format!("{:?} {:?} {:?}\n", it.method, it.item, it.outcome);
            observed.lock().unwrap().push_str(&line);
        },
    );
    let mut out = Vec::new();
    while let Some(part) = reply.next().await.unwrap() {
        out.extend(part);
    }
    drop(reply);
    assert_eq!(server.uses(), 0);
    let log = log.lock().unwrap().clone();
    (serde_json::from_slice(&out).unwrap(), log)
}

#[tokio::test]
async fn a_batch_answers_each_request_in_order() {
    let server = server();
    server.set_max_file(1000);
    let big = "\"é".repeat(PART_MAX);
    server.put_resource("big", None, &big);
    let read = json!({"uri": "wlm://resources/big"});
    let initialize = json!({"protocolVersion": "2025-03-26"});
    let (replies, log) = run_batch(
        &server,
        &[
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            ping(1),
            json!({"jsonrpc": "2.0", "id": "r", "method": "resources/read", "params": read}),
            json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": initialize}),
            json!(5),
            json!([ping(4)]),
            json!({"jsonrpc": "2.0", "id": 5, "method": "unknown"}),
            json!({"jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {"name": "failing"}}),
        ],
        Calls::default(),
    )
    .await;
    let replies = replies.as_array().unwrap();
    assert_eq!(replies.len(), 7);
    assert_eq!(replies[0], json!({"jsonrpc": "2.0", "id": 1, "result": {}}));
    assert_eq!(replies[1]["id"], "r");
    assert_eq!(replies[1]["result"]["contents"][0]["text"], *big);
    for (index, id, code) in [
        (2, json!(3), -32600),
        (3, Value::Null, -32600),
        (4, Value::Null, -32600),
        (5, json!(5), -32601),
    ] {
        assert_eq!(replies[index]["id"], id);
        assert_eq!(replies[index]["error"]["code"], code);
    }
    assert_eq!(replies[6]["result"]["isError"], true);
    assert!(
        log.starts_with("Some(\"ping\") None Some(Success)\n"),
        "{log}"
    );
    assert!(log.ends_with("Some(\"tools/call\") Some(\"failing\") Some(ToolError)\n"));
    assert_eq!(log.lines().count(), 7);
}

#[tokio::test]
async fn batches_exist_only_in_one_version_and_up_to_fifty_messages() {
    let full = batch_body(&Vec::from_iter((0..BATCH_MAX).map(ping)));
    let above = batch_body(&Vec::from_iter((0..=BATCH_MAX).map(ping)));
    for version in Version::ALL {
        let accepted = accept(version, &full);
        if version == Version::V2025_03_26 {
            assert!(matches!(accepted, Ok(Accepted::Batch(batch)) if batch.items.len() == 50));
        } else {
            let (status, code, _) = rejected(accepted);
            assert_eq!((status, code), (Status::Malformed, -32600));
        }
        let (status, code, _) = rejected(accept(version, &above));
        assert_eq!((status, code), (Status::Malformed, -32600));
    }
    // Sem cabeçalho nem sessão, vale 2025-03-26.
    let route = Incoming::parse(&full).unwrap().route(None).unwrap();
    assert_eq!(route, Route::Session(None));
    assert!(Version::ASSUMED.has_batches());
}

#[test]
fn a_batch_without_requests_has_no_reply() {
    let cancel = json!({"requestId": 9});
    let body = batch_body(&[
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": cancel}),
        json!({"jsonrpc": "2.0", "id": 1, "result": {}}),
    ]);
    let Ok(Accepted::Nothing { cancelled }) = accept(Version::V2025_03_26, &body) else {
        panic!("there is nothing to answer");
    };
    assert_eq!(cancelled, [RequestId::Number("9".into())]);
}

#[tokio::test]
async fn a_cancelled_call_in_a_batch_has_no_reply() {
    let server = server();
    let calls = Calls::default();
    let canceller = calls.clone();
    let task = tokio::spawn(async move {
        while !canceller.is_active(1) {
            tokio::task::yield_now().await;
        }
        canceller.cancel(1, &RequestId::Text("slow".into()));
    });
    let stuck = json!({"name": "stuck"});
    let messages = [
        json!({"jsonrpc": "2.0", "id": "slow", "method": "tools/call", "params": stuck}),
        ping(2),
    ];
    let (replies, log) = run_batch(&server, &messages, calls.clone()).await;
    task.await.unwrap();
    assert_eq!(replies, json!([{"jsonrpc": "2.0", "id": 2, "result": {}}]));
    assert!(
        log.starts_with("Some(\"tools/call\") Some(\"stuck\") None\n"),
        "{log}"
    );
    assert!(!calls.is_active(1));
}

// --- Assinaturas -------------------------------------------------------------

async fn listen(server: &MemoryServer, id: Value, filter: Value) -> Feed {
    let mut message: Value =
        serde_json::from_slice(&body(MODERN, "subscriptions/listen", json!({}))).unwrap();
    message["id"] = id;
    message["params"]["notifications"] = filter;
    let body = serde_json::to_vec(&message).unwrap();
    let Ok(Accepted::Request(request)) = accept(MODERN, &body) else {
        panic!("refused");
    };
    let source = MemorySource::single(server.clone());
    let handle = source.open(None).await.unwrap();
    let answer = protocol()
        .answer(request, &handle.enter(), &NoProcesses)
        .await;
    let Answer::Listen(listen) = answer else {
        panic!("not a subscription");
    };
    listen
        .open(async |interest| handle.subscribe(interest).await)
        .await
}

/// Próxima mensagem, a começar pela confirmação.
async fn next(feed: &mut Feed) -> Value {
    let mut message = Vec::new();
    while let Some((part, is_last)) = feed.confirmation() {
        message.extend(part);
        if is_last {
            break;
        }
    }
    if message.is_empty() {
        message = feed.next().await.unwrap();
    }
    serde_json::from_slice(&message).unwrap()
}

#[tokio::test]
async fn a_subscription_confirms_delivers_and_closes() {
    let server = server();
    let uris = json!([
        "wlm://resources/a.md",
        "wlm://resources/none",
        "wlm://resources/a.md",
        "test://unknown",
    ]);
    let filter = json!({
        "toolsListChanged": true,
        "promptsListChanged": false,
        "resourceSubscriptions": uris,
        "futureType": true,
    });
    let mut feed = listen(&server, json!("s\"1"), filter).await;
    assert_eq!(server.uses(), 0);
    let meta = json!({META_SUBSCRIPTION: "s\"1"});
    let accepted = json!({
        "toolsListChanged": true,
        "resourceSubscriptions": ["wlm://resources/a.md", "wlm://resources/none"],
    });
    // Uma mudança anterior à entrega da confirmação vem depois dela.
    server.put_tool(tool("new"));
    assert_eq!(
        next(&mut feed).await,
        json!({
            "jsonrpc": "2.0",
            "method": "notifications/subscriptions/acknowledged",
            "params": {"_meta": meta, "notifications": accepted},
        })
    );
    let notice =
        |method: &str, params: Value| json!({"jsonrpc": "2.0", "method": method, "params": params});
    assert_eq!(
        next(&mut feed).await,
        notice("notifications/tools/list_changed", json!({"_meta": meta}))
    );
    // Não pedidos: prompts e a lista de resources.
    server.remove_prompt("greet");
    server.put_resource("other", None, "x");
    server.put_resource("none", None, "x");
    let params = json!({"_meta": meta, "uri": "wlm://resources/none"});
    assert_eq!(
        next(&mut feed).await,
        notice("notifications/resources/updated", params)
    );

    server.set_availability(crate::content::memory::Availability::Removed);
    let identity = json!({"name": "demo", "title": "Demo \"1\"", "version": "1.2.3"});
    let result = json!({
        "resultType": "complete",
        "_meta": {META_SUBSCRIPTION: "s\"1", META_SERVER: identity},
    });
    assert_eq!(
        next(&mut feed).await,
        json!({"jsonrpc": "2.0", "id": "s\"1", "result": result})
    );
    assert_eq!(feed.next().await, None);
    drop(feed);
    assert!(!server.has_subscribers());
}

#[tokio::test]
async fn every_list_can_be_subscribed_and_the_id_keeps_its_type() {
    let server = server();
    let filter = json!({
        "toolsListChanged": true,
        "promptsListChanged": true,
        "resourcesListChanged": true,
    });
    let mut feed = listen(&server, json!(12), filter.clone()).await;
    let first = next(&mut feed).await;
    assert_eq!(first["params"]["notifications"], filter);
    server.remove_prompt("greet");
    server.remove_resource("a.md");
    for method in [
        "notifications/prompts/list_changed",
        "notifications/resources/list_changed",
    ] {
        let notice = next(&mut feed).await;
        assert_eq!(notice["method"], method);
        assert_eq!(notice["params"]["_meta"], json!({META_SUBSCRIPTION: 12}));
    }
    // Ao desligar, o transporte pede a resposta final.
    let last: Value = serde_json::from_slice(&feed.finish().unwrap()).unwrap();
    assert_eq!(last["id"], 12);
    assert_eq!(feed.finish(), None);

    let mut empty = listen(&server, json!(1), json!({})).await;
    assert_eq!(next(&mut empty).await["params"]["notifications"], json!({}));
}

#[tokio::test]
async fn a_long_confirmation_comes_in_parts() {
    let server = server();
    // Cada `é` ocupa 6 bytes na forma canônica.
    let uris =
        Vec::from_iter((100..356).map(|it| format!("wlm://resources/{it}{}", "é".repeat(110))));
    let filter = json!({"promptsListChanged": true, "resourceSubscriptions": uris});
    let mut feed = listen(&server, json!(1), filter).await;
    let mut message = Vec::new();
    let mut parts = 0;
    while let Some((part, is_last)) = feed.confirmation() {
        assert!(part.len() < 9 * 1024, "{}", part.len());
        message.extend(part);
        parts += 1;
        if is_last {
            break;
        }
    }
    assert!(parts > 15 && feed.confirmation().is_none());
    let message: Value = serde_json::from_slice(&message).unwrap();
    let accepted = &message["params"]["notifications"];
    assert_eq!(accepted["promptsListChanged"], true);
    let expected = uris.iter().map(|uri| uri.replace('é', "%C3%A9"));
    assert_eq!(
        accepted["resourceSubscriptions"],
        json!(Vec::from_iter(expected))
    );
}

#[tokio::test]
async fn subscriptions_are_limited_and_validated() {
    let server = server();
    let uris =
        |count: usize| Vec::from_iter((0..count).map(|index| format!("wlm://resources/{index}")));
    // 256 URIs que somam 64 KiB, mais `extra`.
    let long = |extra: usize| {
        let mut uris = uris(256);
        uris.iter_mut()
            .for_each(|uri| *uri = format!("{uri:a<256}"));
        uris[0].push_str(&"a".repeat(extra));
        uris
    };
    for uris in [uris(256), long(0)] {
        let filter = json!({"notifications": {"resourceSubscriptions": uris}});
        let body = body(MODERN, "subscriptions/listen", filter);
        assert!(accept(MODERN, &body).is_ok());
    }
    for params in [
        json!({"notifications": {"resourceSubscriptions": uris(257)}}),
        json!({"notifications": {"resourceSubscriptions": long(1)}}),
        json!({"notifications": {"resourceSubscriptions": "x"}}),
        json!({"notifications": {"toolsListChanged": 1}}),
        json!({"notifications": 1}),
        json!({}),
    ] {
        let answer = call(&server, MODERN, "subscriptions/listen", params).await;
        assert_eq!(answer.code(), -32602);
    }
}

#[tokio::test]
async fn the_channel_of_older_versions_has_only_the_lists() {
    let hub = ChangeHub::new();
    let mut feed = Feed::lists(hub.subscribe(crate::content::changes::Interest {
        uris: vec![ResourceUri::resource("a").unwrap()],
        ..crate::content::changes::Interest::lists()
    }));
    hub.publish(&Change::Resource(ResourceUri::resource("a").unwrap()));
    for (change, method) in [
        (Change::Tools, "notifications/tools/list_changed"),
        (Change::Prompts, "notifications/prompts/list_changed"),
        (Change::Resources, "notifications/resources/list_changed"),
    ] {
        hub.publish(&change);
        let expected = json!({"jsonrpc": "2.0", "method": method});
        assert_eq!(next(&mut feed).await, expected);
    }
    hub.close();
    assert_eq!(feed.next().await, None);
}

// --- Custos e tarefas --------------------------------------------------------

/// O que o transporte precisa: futures `Send`, que rodem em tarefa própria sem
/// segurar o corpo.
#[tokio::test]
async fn requests_run_in_their_own_task_and_can_be_cancelled() {
    let server = server();
    let calls = Calls::default();
    let tools = Echo::default();
    let started = Arc::clone(&tools.0);
    let request = {
        let body = body(Version::V2025_11_25, "tools/call", json!({"name": "stuck"}));
        match accept(Version::V2025_11_25, &body) {
            Ok(Accepted::Request(request)) => request,
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(request.method(), "tools/call");
    assert_eq!(request.item(), Some("stuck"));
    let id = request.id().clone();
    let call = calls.start(9, id.clone());
    let active = enter(&server).await;
    let task = tokio::spawn(async move {
        let answer = protocol();
        let answer = answer.answer(request, &active, &tools);
        call.run(answer).await.is_none()
    });
    while started.load(Ordering::SeqCst) == 0 {
        tokio::task::yield_now().await;
    }
    calls.cancel(9, &id);
    assert!(task.await.unwrap());
    assert_eq!(server.uses(), 0);
}

/// RAM fixa por canal aberto e por requisição em andamento, sem contar os
/// textos.
#[tokio::test]
async fn open_channels_and_requests_are_small() {
    assert!(size_of::<Feed>() <= 80, "{}", size_of::<Feed>());
    assert!(size_of::<Request>() <= 96, "{}", size_of::<Request>());
    let server = server();
    let active = enter(&server).await;
    let Ok(Accepted::Request(request)) =
        accept(MODERN, &body(MODERN, "tools/call", json!({"name": "echo"})))
    else {
        panic!("refused");
    };
    let protocol = protocol();
    let answer = protocol.answer(request, &active, &NoProcesses);
    assert!(size_of_val(&answer) <= 1024, "{}", size_of_val(&answer));
}
