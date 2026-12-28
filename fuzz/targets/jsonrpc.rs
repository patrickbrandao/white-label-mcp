//! Mensagens JSON-RPC, com lotes e todas as versões (004).
//!
//! Entrada: a primeira linha é `sessão|versão|método|nome`; o resto, o corpo.
//! `sessão` é a versão negociada ou `sse`, para o HTTP+SSE. Os outros três são os
//! cabeçalhos `MCP-Protocol-Version`, `Mcp-Method` e `Mcp-Name`: vazio é ausente,
//! e `auto` em `versão` copia os três do corpo.

// Propriedade: cada requisição tem exatamente uma resposta válida, com o mesmo `id`,
// e cada notificação, nenhuma; na versão nova, só passa o que os cabeçalhos repetem.
#![no_main]

use std::{
    sync::{Arc, LazyLock, Mutex},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use libfuzzer_sys::{fuzz_mutator, fuzz_target};
use serde_json::{Value, json, value::RawValue, value::to_raw_value};
use white_label_mcp::{
    config::RefreshMode,
    content::{
        changes::Interest,
        memory::{MemoryActive, MemoryHandle, MemoryServer, MemorySource},
        model::{
            Command, Environment, Param, ParamType, Prompt, PromptArgument, PromptInfo, Scalar,
            SkillInfo, Template, Tool,
        },
        source::{ActiveServer, ContentSource, ServerHandle},
    },
    protocol::{
        Accepted, Answer, BATCH_MAX, BatchReply, Calls, INVALID_REQUEST, Incoming, Mirror,
        PARSE_ERROR, Protocol, Rejection, Reply, Request, Route, ToolCall, ToolFailed, ToolOutput,
        ToolRunner, Version,
    },
};
use white_label_mcp_fuzz::{
    mutate::{change, mutate},
    pairs, ready,
};

const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const ID_MAX: usize = 1024;

static SERVER: LazyLock<MemoryHandle> = LazyLock::new(|| {
    let source = MemorySource::single(server());
    ready(source.open(None)).expect("the server is available")
});

fuzz_target!(|data: &[u8]| {
    let mut parts = data.splitn(2, |byte| *byte == b'\n');
    let (Some(first), Some(body)) = (parts.next(), parts.next()) else {
        return;
    };
    let mut headers = first.split(|byte| *byte == b'|');
    let mut header = || headers.next().filter(|it| !it.is_empty());
    let (session, version, method, name) = (header(), header(), header(), header());

    let copied = Copied::from_body(body);
    let (declared, mirror) = if version == Some(b"auto") {
        (copied.version(), copied.mirror())
    } else {
        (version, Mirror { method, name })
    };
    let result = handle(session.unwrap_or_default(), declared, &mirror, body);
    check(result, body, declared, &mirror);
});

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    mutate(data, size, max_size, seed, |text, random| {
        let (first, body) = text.split_once('\n')?;
        Some(format!("{first}\n{}", change(body, random)?))
    })
});

/// O que o transporte faria, sem HTTP.
fn handle(
    session: &[u8],
    declared: Option<&[u8]>,
    mirror: &Mirror<'_>,
    body: &[u8],
) -> Result<(Accepted, Version), Rejection> {
    let incoming = Incoming::parse(body)?;
    if session == b"sse" {
        let version = Version::V2024_11_05;
        return Ok((incoming.with_version(version)?, version));
    }
    let (accepted, version) = match incoming.route(declared)? {
        Route::Stateless => (incoming.stateless(mirror), Version::V2026_07_28),
        Route::Initialize => (incoming.with_version(Version::ASSUMED), Version::ASSUMED),
        Route::Session(_) => {
            let negotiated = str::from_utf8(session).ok().and_then(Version::parse);
            let negotiated = negotiated.filter(|it| !it.is_stateless());
            let version = negotiated.unwrap_or(Version::ASSUMED);
            (incoming.with_version(version), version)
        }
    };
    Ok((accepted?, version))
}

fn check(
    result: Result<(Accepted, Version), Rejection>,
    body: &[u8],
    declared: Option<&[u8]>,
    mirror: &Mirror<'_>,
) {
    let text = str::from_utf8(body).unwrap_or_default();
    let batch: Option<Vec<&RawValue>> = serde_json::from_str(text).ok();
    let (accepted, version) = match result {
        Ok(accepted) => accepted,
        Err(rejection) => {
            let (id, code) = check_message(&rejection.to_message());
            assert_eq!(code, Some(rejection.code()));
            if batch.is_none() && pairs(text).is_none() {
                assert!(id.is_none());
                assert!([PARSE_ERROR, INVALID_REQUEST].contains(&rejection.code()));
            } else {
                assert_ne!(rejection.code(), PARSE_ERROR, "valid JSON");
            }
            if let Some(id) = id {
                assert_eq!(Expected::of(text), Expected::Answer(Some(id)));
            }
            return;
        }
    };
    if version.is_stateless() {
        assert_eq!(declared, Some(version.as_str().as_bytes()));
    }
    match accepted {
        Accepted::Nothing { cancelled } => {
            assert!(cancelled.len() <= BATCH_MAX);
            match batch {
                None => assert_eq!(Expected::of(text), Expected::Nothing),
                Some(items) => {
                    assert!((1..=BATCH_MAX).contains(&items.len()));
                    let mut items = items.iter().map(|it| Expected::in_batch(it.get()));
                    assert!(items.all(|it| it == Expected::Nothing));
                }
            }
        }
        Accepted::Request(request) => {
            let Expected::Answer(Some(id)) = Expected::of(text) else {
                panic!("a request without id was accepted");
            };
            if version.is_stateless() {
                check_mirror(&request, text, mirror);
            }
            check_request(request, text, id);
        }
        Accepted::Batch(accepted) => {
            assert_eq!(version, Version::V2025_03_26);
            let items = batch.expect("a batch is a list");
            assert!(items.len() <= BATCH_MAX);
            let expected = items
                .iter()
                .filter_map(|it| match Expected::in_batch(it.get()) {
                    Expected::Nothing => None,
                    Expected::Answer(id) => Some(id),
                });
            let tools = Echo::default();
            let calls = (Calls::default(), 1);
            let mut reply = BatchReply::new(protocol(), accepted, active(), tools, calls, |_| {});
            let mut bytes = Vec::new();
            while let Some(part) = ready(reply.next()).expect("the content is in memory") {
                bytes.extend(part);
            }
            let answers: Vec<&RawValue> =
                serde_json::from_slice(&bytes).expect("a list of answers");
            let answers = answers
                .iter()
                .map(|it| check_message(it.get().as_bytes()).0);
            assert_eq!(Vec::from_iter(answers), Vec::from_iter(expected));
        }
    }
}

/// Uma requisição aceita: uma resposta, com o `id` dela, ou um canal.
fn check_request(request: Request, text: &str, id: Id) {
    let method = request.method();
    let params = serde_json::from_str::<Value>(text).ok();
    let params = params.map(|mut it| it["params"].take());
    let tools = Echo::default();
    let answer = ready(protocol().answer(request, &active(), &tools));
    let mut reply = match answer {
        Answer::Reply(reply) => reply,
        Answer::Listen(listen) => {
            assert_eq!(method, "subscriptions/listen");
            let mut feed = ready(listen.open(async |interest| {
                assert!(interest.uris.len() <= Interest::MAX_URIS);
                let grant = white_label_mcp::content::grant::Grant::always();
                SERVER.subscribe_with(interest, grant).await
            }));
            let mut first = Vec::new();
            while let Some((part, _)) = feed.confirmation() {
                first.extend(part);
            }
            let first: Value = serde_json::from_slice(&first).expect("the confirmation is JSON");
            assert_eq!(first["method"], "notifications/subscriptions/acknowledged");
            let last = feed.finish().expect("the final answer");
            assert_eq!(check_message(&last), (Some(id), None));
            assert!(feed.finish().is_none(), "answered twice");
            return;
        }
    };
    let bytes = collect(&mut reply);
    let (answered, code) = check_message(&bytes);
    assert_eq!(answered, Some(id));
    let message: Value = serde_json::from_slice(&bytes).expect("the answer is JSON");
    let calls = tools.0.lock().unwrap();
    assert!(calls.len() <= usize::from(method == "tools/call"));
    let Some(params) = params.filter(|_| code.is_none()) else {
        return;
    };
    let result = &message["result"];
    match method {
        // Um valor entra no lugar da marcação e não é interpretado de novo.
        "prompts/get" => {
            let value = |name: &str| params["arguments"][name].as_str().unwrap_or_default();
            let expected = format!("Hello, {}!{}", value("who"), value("extra"));
            assert_eq!(result["messages"][0]["content"]["text"], expected);
        }
        "resources/read" => assert_eq!(result["contents"][0]["uri"], params["uri"]),
        "tools/call" => {
            if let [(name, arguments)] = calls.as_slice() {
                assert_eq!(params["name"], **name);
                let sent = params.get("arguments").cloned().unwrap_or(json!({}));
                assert_eq!(serde_json::from_str::<Value>(arguments).unwrap(), sent);
            }
        }
        _ => {}
    }
}

/// 004 RF-07.
fn check_mirror(request: &Request, text: &str, mirror: &Mirror<'_>) {
    assert_eq!(mirror.method, Some(request.method().as_bytes()));
    let Some(item) = request.item().filter(|_| request.method() != "skills/get") else {
        return;
    };
    let name = mirror.name.expect("Mcp-Name is required");
    let encoded = name
        .strip_prefix(b"=?base64?")
        .and_then(|it| it.strip_suffix(b"?="));
    match encoded {
        Some(encoded) => assert_eq!(STANDARD.decode(encoded).unwrap(), item.as_bytes()),
        None => assert_eq!(name, item.as_bytes()),
    }
    if let Ok(body) = serde_json::from_str::<Value>(text) {
        assert_eq!(
            body["params"]["_meta"][META_VERSION],
            request.version().as_str()
        );
        assert!(body["params"]["name"] == item || body["params"]["uri"] == item);
    }
}

// --- O que se espera de uma mensagem -------------------------------------------

/// Identificador, como texto ou com os algarismos do cliente.
#[derive(Debug, PartialEq, Eq)]
enum Id {
    Text(String),
    Number(String),
}

impl Id {
    fn of(raw: &str) -> Option<Self> {
        let id = match raw.starts_with('"') {
            true => Self::Text(serde_json::from_str(raw).ok()?),
            false => Self::Number(raw.to_owned()),
        };
        match &id {
            Self::Text(text) => text.len() <= ID_MAX,
            Self::Number(digits) => {
                let is_digit = |it: char| it.is_ascii_digit();
                digits.len() <= ID_MAX && digits.trim_start_matches('-').chars().all(is_digit)
            }
        }
        .then_some(id)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Expected {
    Nothing,
    Answer(Option<Id>),
}

impl Expected {
    /// Regras do JSON-RPC para uma mensagem.
    fn of(text: &str) -> Self {
        Self::read(text).unwrap_or_else(|answer| answer).0
    }

    /// Em um lote, `initialize` é sempre um erro.
    fn in_batch(text: &str) -> Self {
        match Self::read(text) {
            Ok((Self::Nothing, true)) => Self::Answer(None),
            Ok((expected, _)) | Err((expected, _)) => expected,
        }
    }

    /// O segundo valor diz se é `initialize`.
    fn read(text: &str) -> Result<(Self, bool), (Self, bool)> {
        let invalid = |id| (Self::Answer(id), false);
        let pairs = pairs(text).ok_or(invalid(None))?;
        let field = |name: &str| {
            let mut found = pairs.iter().filter(|(key, _)| key == name);
            match (found.next(), found.next()) {
                (_, Some(_)) => Err(invalid(None)),
                (first, None) => Ok(first.map(|(_, raw)| raw.get())),
            }
        };
        let (id, version, method) = (field("id")?, field("jsonrpc")?, field("method")?);
        let (params, result, error) = (field("params")?, field("result")?, field("error")?);
        let id = match id.map(Id::of) {
            Some(None) => return Err(invalid(None)),
            Some(id) => id,
            None => None,
        };
        let is_object = params.is_none_or(|it| it == "null" || it.starts_with('{'));
        if version != Some("\"2.0\"") || !is_object {
            return Err(invalid(id));
        }
        let Some(method) = method else {
            return match result.or(error) {
                Some(_) => Ok((Self::Nothing, false)),
                None => Err(invalid(id)),
            };
        };
        let Ok(method) = serde_json::from_str::<String>(method) else {
            return Err(invalid(id));
        };
        let expected = match id {
            Some(id) => Self::Answer(Some(id)),
            None => Self::Nothing,
        };
        Ok((expected, method == "initialize"))
    }
}

/// Confere uma resposta e devolve o `id` e o código do erro.
fn check_message(bytes: &[u8]) -> (Option<Id>, Option<i32>) {
    let text = str::from_utf8(bytes).expect("the answer is UTF-8");
    assert!(!text.contains(['\n', '\r']), "it must fit in one SSE line");
    let fields = pairs(text).expect("the answer is a JSON object");
    let names = Vec::from_iter(fields.iter().map(|(name, _)| name.as_str()));
    let (id, rest) = match names.as_slice() {
        ["jsonrpc", "id", rest] => (Some(fields[1].1.get()), rest),
        ["jsonrpc", rest] => (None, rest),
        _ => panic!("unexpected fields: {names:?}"),
    };
    assert_eq!(fields[0].1.get(), "\"2.0\"");
    let id = id.map(|raw| Id::of(raw).expect("the id is valid"));
    let value: Value = serde_json::from_str(fields[fields.len() - 1].1.get()).expect("JSON");
    match *rest {
        "result" => {
            assert!(value.is_object() && id.is_some());
            (id, None)
        }
        "error" => {
            assert!(value["message"].is_string());
            let code = value["code"].as_i64().expect("the code is a number");
            (id, Some(code.try_into().unwrap()))
        }
        other => panic!("unexpected field: {other}"),
    }
}

// --- Apoio ---------------------------------------------------------------------

/// Cabeçalhos corretos para um corpo.
struct Copied {
    body: Value,
    name: Option<Vec<u8>>,
}

impl Copied {
    fn from_body(body: &[u8]) -> Self {
        let body: Value = serde_json::from_slice(body).unwrap_or_default();
        let params = &body["params"];
        let name = params["name"].as_str().or(params["uri"].as_str());
        let name = name.map(
            |name| match name.bytes().all(|it| matches!(it, b' '..=b'~')) {
                true => name.as_bytes().to_owned(),
                false => format!("=?base64?{}?=", STANDARD.encode(name)).into_bytes(),
            },
        );
        Self { body, name }
    }

    fn version(&self) -> Option<&[u8]> {
        let version = &self.body["params"]["_meta"][META_VERSION];
        version.as_str().map(str::as_bytes)
    }

    fn mirror(&self) -> Mirror<'_> {
        Mirror {
            method: self.body["method"].as_str().map(str::as_bytes),
            name: self.name.as_deref(),
        }
    }
}

/// Anota o nome e os argumentos de cada chamada e os devolve.
#[derive(Clone, Default)]
struct Echo(Arc<Mutex<Vec<(String, String)>>>);

impl<A: ActiveServer> ToolRunner<A> for Echo {
    async fn run(&self, _: &A, call: ToolCall<'_>) -> Result<ToolOutput, ToolFailed> {
        let seen = (call.tool.name().to_owned(), call.arguments.to_owned());
        self.0.lock().unwrap().push(seen);
        match call.tool.name() {
            "broken" => Err(ToolFailed),
            "failing" => Ok(ToolOutput::error(call.arguments)),
            _ => Ok(ToolOutput::success(call.arguments)),
        }
    }
}

fn collect(reply: &mut Reply<<MemoryActive as ActiveServer>::Parts>) -> Vec<u8> {
    let mut bytes = Vec::new();
    while let Some(part) = ready(reply.next()).expect("the content is in memory") {
        bytes.extend(part);
    }
    bytes
}

fn protocol() -> Protocol {
    Protocol::new(RefreshMode::Poll, Duration::from_secs(5))
}

fn active() -> MemoryActive {
    SERVER.enter()
}

fn server() -> MemoryServer {
    let server = MemoryServer::new("demo");
    server.set_instructions(Some("Use\nwith \"care\""));
    let argument = |name: &str, required| PromptArgument {
        name: name.into(),
        description: None,
        required,
    };
    let info = PromptInfo {
        name: "greet".into(),
        description: Some("Greets".into()),
        arguments: Box::new([argument("who", true), argument("extra", false)]),
    };
    let body = Template::new("Hello, {{who}}!{{extra}}");
    server.put_prompt(Prompt::new(Arc::new(info), body).unwrap());
    for name in ["echo", "failing", "broken"] {
        let command = Command {
            program: "echo".into(),
            arguments: Box::new([Template::new("{{text}}")]),
            params: Box::new([Param::new("text", ParamType::One(Scalar::String))]),
            environment: Environment::None,
            timeout: None,
        };
        server.put_tool(Tool::command(name, None, command));
    }
    server.put_resource("a.md", Some("text/markdown"), "# A \"quoted\"\n");
    server.put_resource("b c.bin", None, [0xff, 0x00, 0x01, 0x02]);
    let fields = json!({"name": "review", "description": "Reviews"});
    let skill = SkillInfo {
        name: "review".into(),
        description: "Reviews".into(),
        frontmatter: to_raw_value(&fields).unwrap(),
    };
    let files: [(&str, &[u8]); 2] = [("SKILL.md", b"---\n---\nDo it."), ("a.png", &[0x89, 0xff])];
    server.put_skill(skill, &files);
    server
}
