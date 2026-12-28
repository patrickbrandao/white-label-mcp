//! Transportes de ponta a ponta, sobre um servidor em memória. Quase tudo chama
//! o serviço diretamente, o que permite adiantar o relógio; o que depende de uma
//! conexão real passa por [`server::serve`].

use std::{
    pin::{Pin, pin},
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    task::{Context, Poll},
};

use axum::{
    body::{Bytes, HttpBody},
    http::Method,
};
use hyper::body::Frame;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc},
    time::{Instant, sleep, timeout},
};

use super::{
    body::BODY_MAX,
    observer::Record,
    server::{Limits, ShutdownTrigger},
    session::SessionId,
    *,
};
use crate::{
    config::Token,
    content::{
        memory::{Availability, MemoryServer, MemorySource},
        model::{Command, Environment, Prompt, PromptArgument, PromptInfo, Template, Tool},
        source::{ActiveServer, PART_MAX},
    },
    protocol::{ToolCall, ToolFailed, ToolOutput, Version},
    tools::max_text,
};

const MODERN: &str = "2026-07-28";
const LEGACY: [&str; 4] = ["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LIMIT: Duration = Duration::from_secs(5);

// --- Apoio -------------------------------------------------------------------

/// Executor de mentira. A tool `stuck` só termina com [`Tools::release`].
#[derive(Clone)]
struct Tools(Arc<ToolState>);

struct ToolState {
    running: AtomicUsize,
    finished: AtomicUsize,
    gate: Semaphore,
}

struct Runner {
    tools: Tools,
    client: ClientIp,
}

struct Running(Arc<ToolState>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, SeqCst);
    }
}

impl Tools {
    fn new() -> Self {
        Self(Arc::new(ToolState {
            running: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            gate: Semaphore::new(0),
        }))
    }

    fn release(&self) {
        self.0.gate.add_permits(1);
    }

    fn running(&self) -> usize {
        self.0.running.load(SeqCst)
    }

    fn finished(&self) -> usize {
        self.0.finished.load(SeqCst)
    }

    async fn wait_running(&self, count: usize) {
        eventually("tools em execução", || self.running() == count).await;
    }
}

impl<A: ActiveServer> ToolRunner<A> for Runner {
    async fn run(&self, server: &A, call: ToolCall<'_>) -> Result<ToolOutput, ToolFailed> {
        let state = &self.tools.0;
        state.running.fetch_add(1, SeqCst);
        let _running = Running(Arc::clone(state));
        match call.tool.name() {
            "stuck" | "worst" => state.gate.acquire().await.unwrap().forget(),
            "panics" => panic!("falha proposital do teste"),
            _ => {}
        }
        state.finished.fetch_add(1, SeqCst);
        if call.tool.name() == "worst" {
            // Cada byte vira seis no JSON.
            let size = max_text(server.limits().tool_max_output);
            return Ok(ToolOutput::error("\u{1}".repeat(size)));
        }
        if call.tool.name() == "large" {
            return Ok(ToolOutput::success("x".repeat(128 * 1024)));
        }
        Ok(ToolOutput::success(format!("for {}", self.client.ip)))
    }
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let wait = async {
        while !check() {
            sleep(Duration::from_millis(1)).await;
        }
    };
    timeout(LIMIT, wait).await.expect(what);
}

/// Cada registro, em uma linha.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<String>>>);

impl RequestObserver for Log {
    fn request(&self, record: &Record<'_>) {
        let text = |value: Option<&str>| value.unwrap_or("-").to_owned();
        self.0.lock().unwrap().push(format!(
            "{} {} {} {} {} {} {} {:?}",
            record.http_method,
            text(record.endpoint.map(Endpoint::as_str)),
            text(record.server),
            text(record.version.map(Version::as_str)),
            text(record.method),
            text(record.raw_method),
            text(record.item),
            record.result,
        ));
    }
}

impl Log {
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut self.0.lock().unwrap())
    }

    #[track_caller]
    fn assert(&self, expected: &[&str]) {
        assert_eq!(self.take(), expected);
    }
}

type MakeRunner = Box<dyn Fn(ClientIp) -> Runner + Send + Sync>;

struct Harness {
    service: Arc<Service<MemorySource, MakeRunner>>,
    server: MemoryServer,
    tools: Tools,
    log: Log,
    trigger: ShutdownTrigger,
    shutdown: Shutdown,
}

fn demo() -> MemoryServer {
    let server = MemoryServer::new("demo");
    server.set_instructions(Some("Use with care"));
    for name in ["echo", "stuck", "panics", "large", "worst"] {
        let command = Command {
            program: "echo".into(),
            arguments: Box::new([]),
            params: Box::new([]),
            environment: Environment::None,
            timeout: None,
        };
        server.put_tool(Tool::command(name, None, command));
    }
    server.put_prompt(prompt("greet"));
    server.put_resource("big.txt", None, "x".repeat(5 * PART_MAX));
    server
}

fn prompt(name: &str) -> Prompt {
    let info = PromptInfo {
        name: name.into(),
        description: None,
        arguments: Box::new([PromptArgument {
            name: "who".into(),
            description: None,
            required: false,
        }]),
    };
    Prompt::new(Arc::new(info), Template::new("Hi, {{who}}")).unwrap()
}

impl Harness {
    fn new() -> Self {
        Self::with(&[])
    }

    fn with(variables: &[(&str, &str)]) -> Self {
        let server = demo();
        Self::build(server.clone(), MemorySource::single(server), variables)
    }

    fn build(server: MemoryServer, source: MemorySource, variables: &[(&str, &str)]) -> Self {
        let config = Config::from_lookup(|name| {
            let found = variables.iter().find(|(variable, _)| *variable == name);
            found.map(|(_, value)| value.into())
        });
        let (trigger, shutdown) = server::shutdown_channel();
        let tools = Tools::new();
        let log = Log::default();
        let runner = {
            let tools = tools.clone();
            move |client| Runner {
                tools: tools.clone(),
                client,
            }
        };
        let service = Service::new(
            &config.unwrap(),
            source,
            Box::new(runner) as MakeRunner,
            shutdown.clone(),
            Arc::new(log.clone()),
        );
        Self {
            service: Arc::new(service),
            server,
            tools,
            log,
            trigger,
            shutdown,
        }
    }

    async fn send(&self, request: Request) -> Reply {
        Reply(Arc::clone(&self.service).handle(request).await)
    }

    /// `initialize` pelo caminho normal; devolve a sessão.
    async fn open(&self, version: &str) -> String {
        let reply = self.send(initialize(version)).await;
        assert_eq!(reply.status(), 200);
        let session = reply.header("mcp-session-id").unwrap().to_owned();
        self.log.take();
        session
    }

    async fn call(&self, version: &str, session: &str, method: &str, params: Value) -> Reply {
        self.send(call(version, session, method, params)).await
    }

    fn sessions(&self) -> usize {
        self.service.sessions.len()
    }

    /// Atende conexões reais.
    async fn listen(&self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let service = Arc::clone(&self.service);
        let app = Router::new().fallback(move |request| Arc::clone(&service).handle(request));
        let serve = server::serve(listener, app, self.shutdown.clone(), Limits::default());
        tokio::spawn(serve);
        address
    }
}

/// Conexão HTTP+SSE.
struct Connection {
    channel: Reply,
    /// Endereço recebido no evento `endpoint`.
    messages: String,
}

impl Connection {
    async fn open(harness: &Harness, path: &str) -> Self {
        let mut channel = harness.send(get(path)).await;
        channel.assert_event_stream();
        let first = channel.chunk().await.unwrap().unwrap();
        let messages = first.strip_prefix("event: endpoint\ndata: ").unwrap();
        let messages = messages.strip_suffix("\n\n").unwrap().to_owned();
        Self { channel, messages }
    }

    /// Aberta e com a versão 2024-11-05 negociada.
    async fn ready(harness: &Harness) -> Self {
        let mut connection = Self::open(harness, "/sse").await;
        let params = json!({"protocolVersion": "2024-11-05"});
        let found = connection.call(harness, "initialize", params).await;
        assert_eq!(found["result"]["protocolVersion"], "2024-11-05");
        harness.log.take();
        connection
    }

    fn post(&self, body: impl Into<Body>) -> Request {
        let headers = [("content-type", "application/json")];
        request(Method::POST, &self.messages, &headers, body.into())
    }

    /// Envia a requisição e confere que ela foi aceita sem resposta no POST.
    async fn start(&self, harness: &Harness, id: i32, method: &str, params: Value) {
        let body = message(json!(id), method, params).to_string();
        let reply = harness.send(self.post(body)).await;
        assert_eq!(reply.status(), 202);
        assert_eq!(reply.text().await.0, "");
    }

    async fn call(&mut self, harness: &Harness, method: &str, params: Value) -> Value {
        self.start(harness, 7, method, params).await;
        self.channel.message().await
    }
}

struct Reply(Response);

impl Reply {
    fn status(&self) -> u16 {
        self.0.status().as_u16()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.0.headers().get(name).map(|it| it.to_str().unwrap())
    }

    /// Próximo pedaço do corpo; `None` no fim.
    async fn chunk(&mut self) -> Option<Result<String, axum::Error>> {
        let body = self.0.body_mut();
        let frame = std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await?;
        Some(frame.map(|frame| {
            let bytes = frame.into_data().unwrap();
            String::from_utf8(bytes.into()).unwrap()
        }))
    }

    async fn text(mut self) -> (String, usize) {
        let (mut text, mut parts) = (String::new(), 0);
        while let Some(chunk) = self.chunk().await {
            text += &chunk.unwrap();
            parts += 1;
        }
        (text, parts)
    }

    async fn json(self) -> Value {
        assert_eq!(self.header("content-type"), Some("application/json"));
        serde_json::from_str(&self.text().await.0).unwrap()
    }

    /// Próxima mensagem de um canal.
    async fn message(&mut self) -> Value {
        let text = timeout(LIMIT, self.chunk()).await.expect("sem evento");
        let text = text.expect("o canal foi fechado").unwrap();
        let mut text = text;
        // Uma resposta longa vem em partes, sem outro evento no meio.
        while !text.ends_with("\n\n") {
            text += &self.chunk().await.expect("evento incompleto").unwrap();
        }
        let data = text.strip_prefix("event: message\ndata: ");
        let data = data.and_then(|data| data.strip_suffix("\n\n"));
        serde_json::from_str(data.unwrap_or_else(|| panic!("{text}"))).unwrap()
    }

    async fn assert_closed(&mut self) {
        assert!(
            timeout(LIMIT, self.chunk())
                .await
                .expect("aberto")
                .is_none()
        );
    }

    async fn is_quiet(&mut self) -> bool {
        timeout(Duration::from_millis(20), self.chunk())
            .await
            .is_err()
    }

    #[track_caller]
    fn assert_event_stream(&self) {
        assert_eq!(self.status(), 200);
        assert_eq!(self.header("content-type"), Some("text/event-stream"));
        assert_eq!(self.header("x-accel-buffering"), Some("no"));
        assert_eq!(self.header("cache-control"), Some("no-cache"));
    }
}

fn request(method: Method, path: &str, headers: &[(&str, &str)], body: Body) -> Request {
    let mut request = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        request = request.header(*name, *value);
    }
    let mut request = request.body(body).unwrap();
    let peer: SocketAddr = "45.80.10.20:1234".parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    request
}

/// POST em `/mcp` com os cabeçalhos comuns.
fn post(headers: &[(&str, &str)], body: impl Into<Body>) -> Request {
    let common = [
        ("content-type", "application/json"),
        ("accept", "application/json, text/event-stream"),
    ];
    request(
        Method::POST,
        "/mcp",
        &[&common, headers].concat(),
        body.into(),
    )
}

fn message(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn initialize(version: &str) -> Request {
    let params = json!({"protocolVersion": version, "capabilities": {}, "clientInfo": {}});
    post(&[], message(json!(1), "initialize", params).to_string())
}

/// Requisição correta de qualquer versão. Em 2026-07-28, a sessão é ignorada.
fn call(version: &str, session: &str, method: &str, mut params: Value) -> Request {
    if version != MODERN {
        return raw(
            version,
            session,
            message(json!(7), method, params).to_string(),
        );
    }
    let name = params["name"].as_str().or(params["uri"].as_str());
    let name = name.unwrap_or_default().to_owned();
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MODERN,
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let headers = [
        ("mcp-protocol-version", MODERN),
        ("mcp-method", method),
        ("mcp-name", &name),
    ];
    post(&headers, message(json!(7), method, params).to_string())
}

fn raw(version: &str, session: &str, body: impl Into<Body>) -> Request {
    let headers = [
        ("mcp-protocol-version", version),
        ("mcp-session-id", session),
    ];
    post(&headers, body)
}

fn without_body(method: Method, session: &str) -> Request {
    let headers = [("accept", "text/event-stream"), ("mcp-session-id", session)];
    request(method, "/mcp", &headers, Body::empty())
}

fn get(path: &str) -> Request {
    let headers = [("accept", "text/event-stream")];
    request(Method::GET, path, &headers, Body::empty())
}

fn cancelled(id: i32) -> String {
    let params = json!({"requestId": id});
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": params}).to_string()
}

/// Corpo que entrega o que chega pelo canal, sem anunciar o tamanho.
struct Trickle(mpsc::Receiver<Vec<u8>>);

impl HttpBody for Trickle {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let chunk = self.0.poll_recv(cx);
        chunk.map(|chunk| chunk.map(|bytes| Ok(Frame::data(bytes.into()))))
    }
}

/// Corpo que não pode ser lido.
struct Untouchable;

impl HttpBody for Untouchable {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        panic!("o corpo foi lido");
    }
}

// --- Rotas e cabeçalhos ------------------------------------------------------

#[test]
fn paths_are_split_without_decoding() {
    let mcp = |name| Some((name, Endpoint::Mcp));
    for (path, expected) in [
        ("/mcp", mcp(None)),
        ("/a/mcp", mcp(Some("a"))),
        ("/mcp/mcp", mcp(Some("mcp"))),
        ("/a%2fb/mcp", mcp(Some("a%2fb"))),
        ("//mcp", mcp(Some(""))),
        ("/sse", Some((None, Endpoint::Sse))),
        ("/a/messages", Some((Some("a"), Endpoint::Messages))),
        ("/a/b/mcp", None),
        ("/mcp/", None),
        ("/", None),
        ("", None),
        ("mcp", None),
        ("*", None),
        ("/MCP", None),
    ] {
        assert_eq!(Endpoint::locate(path), expected, "{path}");
    }
}

#[tokio::test]
async fn each_mode_has_its_routes() {
    let single = Harness::new();
    let source = MemorySource::multi([("a", demo()), ("b", demo())]);
    let multi = Harness::build(demo(), source, &[]);
    for (path, expected) in [
        ("/mcp", [200, 404]),
        ("/a/mcp", [404, 200]),
        ("/b/mcp", [404, 200]),
        ("/c/mcp", [404, 404]),
        ("/a/b/mcp", [404, 404]),
        ("/", [404, 404]),
    ] {
        for (harness, expected) in [&single, &multi].into_iter().zip(expected) {
            let mut request = initialize("2025-11-25");
            *request.uri_mut() = path.parse().unwrap();
            assert_eq!(harness.send(request).await.status(), expected, "{path}");
        }
    }
    // 010 RF-14: até uma rota que não existe tem registro.
    single.log.take();
    let request = request_to(Method::PUT, "/token?a=token");
    assert_eq!(single.send(request).await.status(), 404);
    single.log.assert(&["PUT - - - - - - Refused(404)"]);
}

#[tokio::test]
async fn service_keeps_the_health_route() {
    let harness = Harness::new();
    let config = Config::from_lookup(|_| None).unwrap();
    let source = MemorySource::single(demo());
    let tools = |_: ClientIp| crate::protocol::NoProcesses;
    let shutdown = harness.shutdown.clone();
    let app = service(&config, source, tools, shutdown, observer::Unobserved);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let serve = server::serve(listener, app, harness.shutdown.clone(), Limits::default());
    tokio::spawn(serve);
    for (path, expected) in [("/healthz", "200"), ("/mcp", "405"), ("/x", "404")] {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let text = format!("PUT {path} HTTP/1.1\r\nhost: x\r\nconnection: close\r\n\r\n");
        let text = match path {
            "/healthz" => text.replace("PUT", "GET"),
            _ => text,
        };
        stream.write_all(text.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with(&format!("HTTP/1.1 {expected}")));
    }
}

#[tokio::test]
async fn other_methods_are_refused() {
    let harness = Harness::new();
    for method in [Method::PUT, Method::PATCH, Method::HEAD, Method::OPTIONS] {
        let reply = harness.send(without_body(method, "x")).await;
        assert_eq!(reply.status(), 405);
        assert_eq!(reply.header("allow"), Some("GET, POST, DELETE"));
    }
    // Na versão nova, só há POST.
    for method in [Method::GET, Method::DELETE] {
        let headers = [("mcp-protocol-version", MODERN)];
        let reply = request(method, "/mcp", &headers, Body::empty());
        let reply = harness.send(reply).await;
        assert_eq!(reply.status(), 405);
        assert_eq!(reply.header("allow"), Some("POST"));
    }
}

#[tokio::test]
async fn formats_are_negotiated() {
    let harness = Harness::new();
    let status = async |headers: &[(&str, &str)], params: Value| {
        let body = message(json!(1), "initialize", params).to_string();
        let request = request(Method::POST, "/mcp", headers, body.into());
        harness.send(request).await.status()
    };
    let json = ("content-type", "application/json");
    let params = json!({"protocolVersion": "2025-11-25"});
    for (accept, expected) in [
        ("application/json, text/event-stream", 200),
        ("application/json", 200),
        ("text/event-stream;q=0.5 , Application/JSON;q=0.9", 200),
        ("*/*", 200),
        ("application/*", 200),
        ("text/event-stream", 406),
        ("application/json;q=0, text/html", 406),
        // 004 RF-28: vale o que diz o tipo, e não o curinga, em qualquer ordem.
        ("application/json;q=0, */*", 406),
        ("*/*, application/json;q=0", 406),
        ("application/json; Q=0.000, application/*", 406),
        ("application/*;q=0, */*", 406),
        ("application/json;q=0, application/json", 406),
        ("*/*;q=0", 406),
        ("application/json, */*;q=0", 200),
        ("application/json;q=0.1, application/*;q=0", 200),
        ("application/*;q=0.1, */*;q=0", 200),
        ("text/event-stream;q=0, */*", 200),
        ("text/*", 406),
        ("json", 406),
        ("", 406),
    ] {
        let found = status(&[json, ("accept", accept)], params.clone()).await;
        assert_eq!(found, expected, "{accept}");
    }
    assert_eq!(status(&[json], params.clone()).await, 200);
    let split = [json, ("accept", "text/html"), ("accept", "*/*")];
    assert_eq!(status(&split, params.clone()).await, 200);

    for (kind, expected) in [
        ("application/json; charset=utf-8", 200),
        ("APPLICATION/JSON", 200),
        ("text/plain", 415),
        ("application/json-rpc", 415),
        ("", 415),
    ] {
        let found = status(&[("content-type", kind)], params.clone()).await;
        assert_eq!(found, expected, "{kind}");
    }
    assert_eq!(status(&[], params).await, 415);

    // Um canal só pode ser respondido em SSE.
    let session = harness.open("2025-11-25").await;
    for (accept, expected) in [
        ("application/json", 406),
        ("text/event-stream;q=0, */*", 406),
        ("application/json, text/*;q=0, */*;q=0.1", 406),
        ("*/*", 200),
    ] {
        let params = json!({"notifications": {}});
        let listen = call(MODERN, "", "subscriptions/listen", params);
        for mut channel in [listen, without_body(Method::GET, &session), get("/sse")] {
            let value = HeaderValue::from_static(accept);
            channel.headers_mut().insert(header::ACCEPT, value);
            let uri = channel.uri().clone();
            let found = harness.send(channel).await.status();
            assert_eq!(found, expected, "{uri} {accept}");
        }
    }
}

// --- Acesso ------------------------------------------------------------------

/// 001 RF-06: nada do corpo é lido antes de conferir o acesso.
#[tokio::test]
async fn access_is_checked_before_the_body() {
    let harness = Harness::with(&[("WLM_TOKEN", "global")]);
    let refused = async |headers: &[(&str, &str)], status: u16| {
        let reply = harness.send(post(headers, Body::new(Untouchable))).await;
        assert_eq!(reply.status(), status, "{headers:?}");
        reply
    };
    let bearer = ("authorization", "Bearer global");
    let local = ("origin", "http://localhost:3000");
    refused(&[bearer, ("origin", "https://evil.example")], 403).await;
    harness.log.assert(&["POST /mcp - - - - - Refused(403)"]);

    let reply = refused(&[local], 401).await;
    assert_eq!(reply.header("www-authenticate"), Some("Bearer"));
    // Sem isso, o navegador esconderia o motivo.
    assert_eq!(
        reply.header("access-control-allow-origin"),
        Some("http://localhost:3000")
    );
    harness.log.assert(&["POST /mcp demo - - - - Refused(401)"]);

    harness.server.set_availability(Availability::Unavailable);
    refused(&[bearer], 503).await;
    harness.server.set_availability(Availability::Removed);
    refused(&[bearer], 404).await;
    assert_eq!(harness.server.entered(), 0);
    harness.log.take();

    // A consulta prévia nunca traz o token e não é uma requisição do MCP.
    let headers = [local, ("access-control-request-method", "POST")];
    let preflight = request(Method::OPTIONS, "/mcp", &headers, Body::empty());
    assert_eq!(harness.send(preflight).await.status(), 204);
    harness.log.assert(&[]);
}

#[tokio::test]
async fn unavailable_server_is_named_in_the_log() {
    let source = MemorySource::multi([("a", demo())]);
    let server = MemoryServer::new("b");
    server.set_availability(Availability::Unavailable);
    let multi = MemorySource::multi([("b", server)]);
    for (source, path, expected) in [
        (source, "/%0a/mcp", "POST /mcp - - - - - Refused(404)"),
        (multi, "/b/mcp", "POST /mcp b - - - - Refused(503)"),
    ] {
        let harness = Harness::build(demo(), source, &[]);
        let mut request = initialize("2025-11-25");
        *request.uri_mut() = path.parse().unwrap();
        harness.send(request).await;
        harness.log.assert(&[expected]);
    }
}

#[tokio::test]
async fn request_without_a_peer_address_is_an_error() {
    let harness = Harness::new();
    let mut request = initialize("2025-11-25");
    request.extensions_mut().clear();
    assert_eq!(harness.send(request).await.status(), 500);
}

/// Repetido, um cabeçalho poderia dizer uma coisa ao proxy e outra aqui.
#[tokio::test]
async fn repeated_headers_are_not_trusted() {
    let harness = Harness::new();
    for (name, status) in [
        ("mcp-protocol-version", 400),
        ("mcp-method", 400),
        ("mcp-name", 400),
        ("content-type", 415),
    ] {
        let mut request = call(MODERN, "", "prompts/get", json!({"name": "greet"}));
        let value = request.headers()[name].clone();
        request.headers_mut().append(name, value);
        assert_eq!(harness.send(request).await.status(), status, "{name}");
    }
}

// --- Corpo -------------------------------------------------------------------

#[tokio::test]
async fn body_above_the_limit_is_refused() {
    let harness = Harness::new();
    let padded = |size: usize| {
        let mut body = message(json!(1), "ping", json!({}))
            .to_string()
            .into_bytes();
        body.resize(size, b' ');
        body
    };
    let session = harness.open("2025-11-25").await;
    let send = async |body: Body| {
        let reply = harness.send(raw("2025-11-25", &session, body)).await;
        if reply.status() != 200 {
            assert_eq!(reply.header("connection"), Some("close"));
        }
        reply.status()
    };
    let chunked = |body: Vec<u8>| {
        let (sender, receiver) = mpsc::channel(1);
        tokio::spawn(async move {
            for chunk in body.chunks(100_000) {
                if sender.send(chunk.to_vec()).await.is_err() {
                    break;
                }
            }
        });
        Body::new(Trickle(receiver))
    };
    assert_eq!(send(padded(BODY_MAX).into()).await, 200);
    assert_eq!(send(chunked(padded(BODY_MAX))).await, 200);
    assert_eq!(send(padded(BODY_MAX + 1).into()).await, 413);
    assert_eq!(send(chunked(padded(BODY_MAX + 1))).await, 413);
    assert_eq!(harness.service.bodies.free(), 8 * BODY_MAX);
}

#[tokio::test(start_paused = true)]
async fn slow_body_is_refused_after_the_deadline() {
    let harness = Harness::new();
    let (sender, receiver) = mpsc::channel(1);
    let started = Instant::now();
    let slow = harness.send(post(&[], Body::new(Trickle(receiver))));
    let feed = async {
        // Continuar enviando não renova o prazo.
        while sender.send(vec![b' ']).await.is_ok() {
            sleep(Duration::from_secs(1)).await;
        }
    };
    let (reply, ()) = tokio::join!(slow, feed);
    assert_eq!(reply.status(), 408);
    assert_eq!(reply.header("connection"), Some("close"));
    assert_eq!(started.elapsed().as_secs(), 30);
}

#[tokio::test(start_paused = true)]
async fn body_without_progress_is_refused_early() {
    let harness = Harness::new();
    for sent in [1, 100_000] {
        let (sender, receiver) = mpsc::channel(1);
        sender.send(vec![b' '; sent]).await.unwrap();
        let started = Instant::now();
        let reply = harness.send(post(&[], Body::new(Trickle(receiver)))).await;
        assert_eq!(reply.status(), 408);
        assert_eq!(started.elapsed().as_secs(), 5);
    }
    assert_eq!(harness.service.bodies.free(), 8 * BODY_MAX);
}

/// Juntos, os corpos passam muito do teto, e todos chegam pela metade ao mesmo
/// tempo. Ainda assim, um deles sempre pode terminar.
#[tokio::test(start_paused = true)]
async fn partial_bodies_do_not_wait_for_each_other() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    let mut body = message(json!(1), "ping", json!({}))
        .to_string()
        .into_bytes();
    body.resize(BODY_MAX, b' ');
    let started = Instant::now();
    let sent = (0..24).map(|_| {
        let (sender, receiver) = mpsc::channel(1);
        let body = body.clone();
        tokio::spawn(async move {
            for chunk in body.chunks(16 * 1024) {
                // Todos avançam no mesmo passo.
                sleep(Duration::from_millis(1)).await;
                sender.send(chunk.to_vec()).await.unwrap();
            }
        });
        let request = raw("2025-11-25", &session, Body::new(Trickle(receiver)));
        tokio::spawn(Arc::clone(&harness.service).handle(request))
    });
    for reply in Vec::from_iter(sent) {
        assert_eq!(reply.await.unwrap().status(), 200);
    }
    assert!(started.elapsed() < LIMIT, "{:?}", started.elapsed());
    assert_eq!(harness.service.bodies.free(), 8 * BODY_MAX);
}

/// Teto global: os corpos grandes esperam a vez, e os pequenos, não.
#[tokio::test(start_paused = true)]
async fn large_bodies_share_a_limited_room() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    let large = |method: &str, params: Value| {
        let mut body = message(json!(7), method, params).to_string().into_bytes();
        body.resize(BODY_MAX, b' ');
        raw("2025-11-25", &session, body)
    };
    let stuck = || {
        let request = large("tools/call", json!({"name": "stuck"}));
        let service = Arc::clone(&harness.service);
        tokio::spawn(async move { service.handle(request).await.status().as_u16() })
    };
    let calls: Vec<_> = (0..8).map(|_| stuck()).collect();
    harness.tools.wait_running(8).await;
    // Vale enquanto a tool usa os argumentos.
    assert_eq!(harness.service.bodies.free(), 0);
    let ping = harness.call("2025-11-25", &session, "ping", json!({}));
    assert_eq!(ping.await.status(), 200);

    let started = Instant::now();
    assert_eq!(harness.send(large("ping", json!({}))).await.status(), 503);
    assert_eq!(started.elapsed().as_secs(), 30);

    // Liberado um lugar, quem esperava é atendido.
    let (reply, ()) = tokio::join!(harness.send(large("ping", json!({}))), async {
        sleep(Duration::from_secs(1)).await;
        harness.tools.release();
    });
    assert_eq!(reply.status(), 200);
    (0..7).for_each(|_| harness.tools.release());
    for call in calls {
        assert_eq!(call.await.unwrap(), 200);
    }
    assert_eq!(harness.service.bodies.free(), 8 * BODY_MAX);
}

// --- Versão 2026-07-28 -------------------------------------------------------

#[tokio::test]
async fn modern_requests_have_no_session() {
    let harness = Harness::new();
    let mut request = call(MODERN, "", "prompts/list", json!({}));
    let id = HeaderValue::from_static("anything");
    request.headers_mut().insert("mcp-session-id", id);
    let reply = harness.send(request).await;
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.header("mcp-session-id"), None);
    assert_eq!(reply.json().await["result"]["prompts"][0]["name"], "greet");
    assert_eq!(harness.sessions(), 0);

    // O estado HTTP acompanha o erro.
    let reply = harness.call(MODERN, "", "ping", json!({})).await;
    assert_eq!(reply.status(), 404);
    assert_eq!(reply.json().await["error"]["code"], -32601);
    let mut request = call(MODERN, "", "prompts/list", json!({}));
    request.headers_mut().remove("mcp-method");
    let reply = harness.send(request).await;
    assert_eq!(reply.status(), 400);
    assert_eq!(reply.json().await["error"]["code"], -32020);

    let notice = json!({"jsonrpc": "2.0", "method": "notifications/x"}).to_string();
    let reply = post(&[("mcp-protocol-version", MODERN)], notice);
    let reply = harness.send(reply).await;
    assert_eq!(reply.status(), 202);
    assert_eq!(reply.text().await.0, "");
}

/// 004 RF-12 e RF-25: a queda da conexão só cancela na versão nova.
#[tokio::test]
async fn disconnection_cancels_only_modern_calls() {
    let harness = Harness::new();
    let address = harness.listen().await;
    let session = harness.open("2025-11-25").await;
    let start = async |version: &str| {
        let request = call(version, &session, "tools/call", json!({"name": "stuck"}));
        let (parts, body) = request.into_parts();
        let body = Reply(Response::new(body)).text().await.0;
        let mut text = "POST /mcp HTTP/1.1\r\nhost: x\r\n".to_owned();
        for (name, value) in &parts.headers {
            text += &format!("{name}: {}\r\n", value.to_str().unwrap());
        }
        text += &format!("content-length: {}\r\n\r\n{body}", body.len());
        let mut stream = TcpStream::connect(address).await.unwrap();
        stream.write_all(text.as_bytes()).await.unwrap();
        harness.tools.wait_running(1).await;
        stream
    };

    drop(start(MODERN).await);
    harness.tools.wait_running(0).await;
    assert_eq!(harness.tools.finished(), 0);
    let expected = "POST /mcp demo 2026-07-28 tools/call - stuck Cancelled";
    harness.log.assert(&[expected]);

    drop(start("2025-11-25").await);
    sleep(Duration::from_millis(50)).await;
    assert_eq!(harness.tools.running(), 1);
    assert!(harness.server.uses() > 0);
    harness.tools.release();
    harness.tools.wait_running(0).await;
    assert_eq!(harness.tools.finished(), 1);
    eventually("o registro", || !harness.log.0.lock().unwrap().is_empty()).await;
    let expected = "POST /mcp demo 2025-11-25 tools/call - stuck Answered(Success)";
    harness.log.assert(&[expected]);
    assert_eq!(harness.server.uses(), 0);
}

#[tokio::test(start_paused = true)]
async fn subscription_delivers_notices_and_comments() {
    let harness = Harness::new();
    let filter = json!({"notifications": {"promptsListChanged": true}});
    let mut channel = harness
        .call(MODERN, "", "subscriptions/listen", filter)
        .await;
    channel.assert_event_stream();
    let first = channel.message().await;
    assert_eq!(first["method"], "notifications/subscriptions/acknowledged");
    // Aberto, o canal não impede a liberação da RAM.
    assert_eq!(harness.server.uses(), 0);
    let expected = "POST /mcp demo 2026-07-28 subscriptions/listen - - Answered(Success)";
    harness.log.assert(&[expected]);

    let started = Instant::now();
    for seconds in [15, 30] {
        assert_eq!(channel.chunk().await.unwrap().unwrap(), ":\n\n");
        assert_eq!(started.elapsed().as_secs(), seconds);
    }
    harness.server.put_prompt(prompt("other"));
    let notice = channel.message().await;
    assert_eq!(notice["method"], "notifications/prompts/list_changed");

    // Sem a pasta do servidor, o canal termina com a resposta final.
    harness.server.set_availability(Availability::Removed);
    assert_eq!(channel.message().await["id"], 7);
    channel.assert_closed().await;
}

/// 004 RF-11: as URIs de todos os canais dividem um teto, e cada cliente tem
/// no máximo metade dele.
#[tokio::test]
async fn subscribed_uris_have_a_limit_for_the_process() {
    let harness = Harness::new();
    let listen = async |client: &str, count: usize| {
        let uris = (0..count).map(|it| format!("wlm://resources/{it:0>200}"));
        let filter = json!({"resourceSubscriptions": Vec::from_iter(uris)});
        let filter = json!({"notifications": filter});
        let mut request = call(MODERN, "", "subscriptions/listen", filter);
        let peer = SocketAddr::new(client.parse().unwrap(), 1234);
        request.extensions_mut().insert(ConnectInfo(peer));
        harness.send(request).await
    };
    // Abre até a recusa.
    let fill = async |client: &str| {
        let mut open = Vec::new();
        loop {
            let reply = listen(client, 256).await;
            if reply.status() != 200 {
                let refused = (reply.status(), reply.header("retry-after"));
                assert_eq!(refused, (503, Some("5")));
                return open;
            }
            open.push(reply);
        }
    };
    let usage = || harness.service.subscriptions.usage();
    let mut open = fill("45.80.10.1").await;
    assert!(usage().0 <= SUBSCRIPTIONS_MAX / 2);
    let others = fill("45.80.10.2").await;
    assert_eq!(open.len(), others.len());
    let count = open.len() + others.len();
    assert!((20..60).contains(&count), "{count}");
    // Longe da parte dele, o terceiro para no teto do processo: cabe no máximo
    // uma, nas sobras dos outros dois.
    let third = fill("45.80.10.3").await;
    assert!(third.len() <= 1, "{}", third.len());
    assert!(usage().0 <= SUBSCRIPTIONS_MAX);
    drop(third);
    assert_eq!(usage().1, 2);
    assert_eq!(
        harness.log.0.lock().unwrap().last().unwrap(),
        "POST /mcp demo 2026-07-28 - - - Refused(503)"
    );
    // As listas não ocupam o teto.
    let lists = listen("45.80.10.1", 0).await;
    assert_eq!(lists.status(), 200);

    // O espaço volta com o canal fechado, mesmo sem a confirmação lida.
    let mut last = open.pop().unwrap();
    let first = last.message().await;
    let accepted = &first["params"]["notifications"]["resourceSubscriptions"];
    assert_eq!(accepted.as_array().unwrap().len(), 256);
    drop(last);
    assert_eq!(listen("45.80.10.1", 256).await.status(), 200);
    drop(open);
    assert_eq!(usage().1, 1);
    drop((others, lists));
    assert_eq!(usage(), (0, 0));
    assert!(!harness.server.has_subscribers());
}

#[tokio::test]
async fn dropped_channel_leaves_nothing_behind() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    let filter = json!({"notifications": {"promptsListChanged": true}});
    let listen = harness.call(MODERN, "", "subscriptions/listen", filter);
    let channels = [
        listen.await,
        harness.send(without_body(Method::GET, &session)).await,
    ];
    assert!(harness.server.has_subscribers());
    drop(channels);
    assert!(!harness.server.has_subscribers());
}

#[tokio::test]
async fn channels_close_at_once_on_shutdown() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    let filter = json!({"notifications": {}});
    let mut listen = harness
        .call(MODERN, "", "subscriptions/listen", filter)
        .await;
    listen.message().await;
    let mut channel = harness.send(without_body(Method::GET, &session)).await;
    assert!(channel.is_quiet().await);

    harness.trigger.start();
    let last = listen.message().await;
    assert_eq!(last["id"], 7);
    assert_eq!(last["result"]["resultType"], "complete");
    listen.assert_closed().await;
    channel.assert_closed().await;
}

// --- Sessões -----------------------------------------------------------------

#[tokio::test]
async fn initialize_creates_a_session_only_when_it_succeeds() {
    let harness = Harness::new();
    for version in LEGACY {
        let reply = harness.send(initialize(version)).await;
        let id = reply.header("mcp-session-id").unwrap();
        assert_eq!(id.len(), 32);
        assert!(reply.0.headers()["mcp-session-id"].is_sensitive());
        let found = reply.json().await["result"]["protocolVersion"].clone();
        assert_eq!(found, version);
    }
    assert_eq!(harness.sessions(), LEGACY.len());
    harness.log.take();

    harness.server.set_failing(true);
    let failed = harness.send(initialize("2025-11-25")).await;
    assert_eq!(failed.header("mcp-session-id"), None);
    assert_eq!(failed.json().await["error"]["code"], -32603);
    let invalid = post(&[], message(json!(1), "initialize", json!({})).to_string());
    let invalid = harness.send(invalid).await;
    assert_eq!(invalid.header("mcp-session-id"), None);
    assert_eq!(invalid.json().await["error"]["code"], -32602);
    assert_eq!(harness.sessions(), LEGACY.len());
    harness.log.assert(&[
        "POST /mcp demo 2025-11-25 initialize - - Answered(Error(-32603))",
        "POST /mcp demo - - initialize - Answered(Error(-32602))",
    ]);
}

#[tokio::test]
async fn session_is_required_and_belongs_to_a_server() {
    let source = MemorySource::multi([("a", demo()), ("b", demo())]);
    let harness = Harness::build(demo(), source, &[]);
    let at = |mut request: Request, path: &str| {
        *request.uri_mut() = path.parse().unwrap();
        request
    };
    let opened = harness.send(at(initialize("2025-11-25"), "/a/mcp")).await;
    let session = opened.header("mcp-session-id").unwrap().to_owned();
    for (path, id, expected) in [
        ("/a/mcp", None, 400),
        ("/a/mcp", Some("unknown"), 404),
        ("/a/mcp", Some(&*"0".repeat(32)), 404),
        ("/b/mcp", Some(&*session), 404),
    ] {
        for mut request in [
            call("2025-11-25", "", "ping", json!({})),
            without_body(Method::GET, ""),
            without_body(Method::DELETE, ""),
        ] {
            match id {
                Some(id) => {
                    let id = HeaderValue::try_from(id).unwrap();
                    request.headers_mut().insert("mcp-session-id", id)
                }
                None => request.headers_mut().remove("mcp-session-id"),
            };
            let reply = harness.send(at(request, path)).await;
            assert_eq!(reply.status(), expected, "{path} {id:?}");
            // Um erro da versão nova faria o cliente descartar as antigas.
            assert_eq!(reply.json().await["error"]["code"], -32600);
        }
    }
    let ping = call("2025-11-25", &session, "ping", json!({}));
    assert_eq!(harness.send(at(ping, "/a/mcp")).await.status(), 200);
}

#[tokio::test]
async fn missing_version_header_uses_the_negotiated_one() {
    let harness = Harness::new();
    // Só 2025-03-26 aceita lotes, o que revela a versão em uso.
    let batch = json!([message(json!(1), "ping", json!({}))]).to_string();
    for (version, expected) in LEGACY.into_iter().zip([400, 200, 400, 400]) {
        let session = harness.open(version).await;
        let request = post(&[("mcp-session-id", &session)], batch.clone());
        assert_eq!(harness.send(request).await.status(), expected, "{version}");
    }
    let session = harness.open("2025-11-25").await;
    for request in [
        raw("2099-01-01", &session, batch),
        request(
            Method::GET,
            "/mcp",
            &[
                ("mcp-protocol-version", "2099-01-01"),
                ("mcp-session-id", &session),
            ],
            Body::empty(),
        ),
    ] {
        let reply = harness.send(request).await;
        assert_eq!(reply.status(), 400);
        assert_eq!(reply.json().await["error"]["code"], -32022);
    }
}

/// 004 RF-25.
#[tokio::test]
async fn cancelled_call_ends_without_an_answer() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    let stuck = harness.call(
        "2025-11-25",
        &session,
        "tools/call",
        json!({"name": "stuck"}),
    );
    let cancel = async {
        harness.tools.wait_running(1).await;
        // Outra sessão não alcança esta chamada.
        let other = harness.open("2025-11-25").await;
        let reply = harness.send(raw("2025-11-25", &other, cancelled(7))).await;
        assert_eq!(reply.status(), 202);
        assert_eq!(harness.tools.running(), 1);
        let reply = harness.send(raw("2025-11-25", &session, cancelled(7)));
        assert_eq!(reply.await.status(), 202);
    };
    let (reply, ()) = tokio::join!(stuck, cancel);
    assert_eq!(reply.status(), 202);
    assert_eq!(reply.header("content-type"), None);
    assert_eq!(reply.text().await.0, "");
    assert_eq!((harness.tools.running(), harness.tools.finished()), (0, 0));
    let log = harness.log.take();
    let expected = "POST /mcp demo 2025-11-25 tools/call - stuck Cancelled";
    assert!(log.iter().any(|line| line == expected), "{log:?}");
}

#[tokio::test]
async fn delete_ends_the_session_with_its_channel_and_calls() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    let mut channel = harness.send(without_body(Method::GET, &session)).await;
    channel.assert_event_stream();
    let stuck = harness.call(
        "2025-11-25",
        &session,
        "tools/call",
        json!({"name": "stuck"}),
    );
    let end = async {
        harness.tools.wait_running(1).await;
        harness.send(without_body(Method::DELETE, &session)).await
    };
    let (stuck, end) = tokio::join!(stuck, end);
    assert_eq!((stuck.status(), end.status()), (202, 204));
    channel.assert_closed().await;
    let again = harness.send(without_body(Method::DELETE, &session)).await;
    assert_eq!(again.status(), 404);
    harness.log.assert(&[
        "GET /mcp demo 2025-11-25 - - - Accepted",
        "DELETE /mcp demo 2025-11-25 - - - Accepted",
        "POST /mcp demo 2025-11-25 tools/call - stuck Cancelled",
        "DELETE /mcp demo - - - - Refused(404)",
    ]);
}

#[tokio::test(start_paused = true)]
async fn session_channel_receives_the_lists() {
    let harness = Harness::with(&[("WLM_SESSION_TIMEOUT", "1m")]);
    let session = harness.open("2025-06-18").await;
    let mut channel = harness.send(without_body(Method::GET, &session)).await;
    assert_eq!(harness.server.uses(), 0);
    let started = Instant::now();
    for _ in 0..20 {
        assert_eq!(channel.chunk().await.unwrap().unwrap(), ":\n\n");
    }
    // Aberto, mantém a sessão.
    assert_eq!(started.elapsed().as_secs(), 300);
    assert_eq!(harness.sessions(), 1);
    harness.server.put_prompt(prompt("other"));
    let notice = channel.message().await;
    let expected = json!({"jsonrpc": "2.0", "method": "notifications/prompts/list_changed"});
    assert_eq!(notice, expected);

    // Um aviso vai para um canal só: o mais novo.
    let mut newer = harness.send(without_body(Method::GET, &session)).await;
    channel.assert_closed().await;
    harness.server.put_prompt(prompt("another"));
    newer.message().await;
    drop(newer);
    sleep(Duration::from_secs(61)).await;
    assert_eq!(harness.sessions(), 0);
}

#[tokio::test]
async fn tool_receives_the_client_address() {
    let harness = Harness::new();
    for version in ["2025-11-25", MODERN] {
        let session = harness.open("2025-11-25").await;
        let params = json!({"name": "echo"});
        let reply = harness.call(version, &session, "tools/call", params).await;
        let text = reply.json().await["result"]["content"][0]["text"].clone();
        assert_eq!(text, "for 45.80.10.20");
    }
}

/// O panic de uma tool fecha a conexão, e o servidor continua.
#[tokio::test]
async fn panic_in_a_tool_reaches_the_connection() {
    let harness = Harness::new();
    let session = harness.open("2025-11-25").await;
    for version in ["2025-11-25", MODERN] {
        let request = call(version, &session, "tools/call", json!({"name": "panics"}));
        let service = Arc::clone(&harness.service);
        let task = tokio::spawn(async move { service.handle(request).await });
        assert!(task.await.unwrap_err().is_panic());
    }
    let ping = harness.call("2025-11-25", &session, "ping", json!({}));
    assert_eq!(ping.await.status(), 200);
    assert_eq!(harness.server.uses(), 0);
}

// --- Lotes e respostas longas ------------------------------------------------

#[tokio::test]
async fn batch_is_answered_and_recorded_item_by_item() {
    let harness = Harness::new();
    let session = harness.open("2025-03-26").await;
    let big = json!({"uri": "wlm://resources/big.txt"});
    let small = json!([
        message(json!(1), "ping", json!({})),
        message(json!(2), "x/y", json!({})),
        message(json!(3), "tools/call", json!({"name": "echo"})),
    ]);
    let reply = harness.send(raw("2025-03-26", &session, small.to_string()));
    let (text, parts) = reply.await.text().await;
    assert_eq!(parts, 1);
    let answers: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answers.as_array().unwrap().len(), 3);
    harness.log.assert(&[
        "POST /mcp demo 2025-03-26 ping - - Answered(Success)",
        "POST /mcp demo 2025-03-26 - - - Answered(Error(-32601))",
        "POST /mcp demo 2025-03-26 tools/call - echo Answered(Success)",
    ]);

    let large = json!([
        message(json!(1), "resources/read", big),
        message(json!(2), "ping", json!({})),
    ]);
    let reply = harness.send(raw("2025-03-26", &session, large.to_string()));
    let reply = reply.await;
    assert_eq!(reply.header("content-type"), Some("application/json"));
    let (text, parts) = reply.text().await;
    assert!(parts > 1);
    let answers: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(answers[1]["id"], 2);
    assert_eq!(harness.server.uses(), 0);
}

#[tokio::test]
async fn batch_survives_the_connection_and_can_be_cancelled() {
    let harness = Harness::new();
    let session = harness.open("2025-03-26").await;
    let stuck = json!({"name": "stuck"});
    let batch = || {
        let calls = [7, 8].map(|id| message(json!(id), "tools/call", stuck.clone()));
        raw("2025-03-26", &session, json!(calls).to_string())
    };
    {
        let mut dropped = pin!(harness.send(batch()));
        tokio::select! {
            _ = &mut dropped => panic!("a resposta não podia estar pronta"),
            () = harness.tools.wait_running(1) => {}
        }
    }
    harness.tools.release();
    harness.tools.release();
    eventually("o lote", || harness.tools.finished() == 2).await;

    let cancel = async {
        for id in [7, 8] {
            harness.tools.wait_running(1).await;
            // A segunda só pode ser cancelada depois de começar.
            sleep(Duration::from_millis(20)).await;
            harness
                .send(raw("2025-03-26", &session, cancelled(id)))
                .await;
        }
    };
    let (reply, ()) = tokio::join!(harness.send(batch()), cancel);
    assert_eq!(reply.status(), 202);
    assert_eq!(reply.text().await.0, "");
}

fn stuck_batch(session: &str) -> Request {
    let calls = ["stuck", "echo", "echo"].map(|name| json!({"name": name}));
    let calls = calls.map(|params| message(json!(7), "tools/call", params));
    raw("2025-03-26", session, json!(calls).to_string())
}

impl Harness {
    fn is_busy(&self, session: &str) -> bool {
        let id = SessionId::parse(session.as_bytes()).unwrap();
        self.service.calls.is_active(id.key())
    }
}

/// 004 RF-16.
#[tokio::test]
async fn delete_cancels_the_calls_of_a_batch_that_did_not_start() {
    let harness = Harness::new();
    let session = harness.open("2025-03-26").await;
    let end = async {
        harness.tools.wait_running(1).await;
        harness.send(without_body(Method::DELETE, &session)).await
    };
    let (batch, end) = tokio::join!(harness.send(stuck_batch(&session)), end);
    assert_eq!((batch.status(), end.status()), (202, 204));
    assert_eq!((harness.tools.running(), harness.tools.finished()), (0, 0));
    eventually("o fim do lote", || !harness.is_busy(&session)).await;
    assert_eq!(harness.server.uses(), 0);
    // Cada requisição continua com o seu registro.
    harness.log.assert(&[
        "DELETE /mcp demo 2025-03-26 - - - Accepted",
        "POST /mcp demo 2025-03-26 tools/call - stuck Cancelled",
        "POST /mcp demo 2025-03-26 tools/call - echo Cancelled",
        "POST /mcp demo 2025-03-26 tools/call - echo Cancelled",
    ]);
}

/// 004 RF-18: um lote protege a sessão dele. Se ainda assim ela ceder o lugar, as
/// chamadas terminam: só o cliente as cancela.
#[tokio::test]
async fn batch_survives_the_session_limit() {
    let harness = Harness::with(&[("WLM_SESSION_MAX", "2")]);
    let session = harness.open("2025-03-26").await;
    let open = async || harness.open("2025-11-25").await;
    let limit = async {
        harness.tools.wait_running(1).await;
        let ping = async |version, session: &str| {
            let reply = harness.call(version, session, "ping", json!({}));
            reply.await.status()
        };
        let (idle, busy) = (open().await, open().await);
        // A do lote é a mais antiga, e fica.
        assert_eq!(ping("2025-11-25", &idle).await, 404);
        assert_eq!(ping("2025-03-26", &session).await, 200);
        let stuck = json!({"name": "stuck"});
        let request = harness.call("2025-11-25", &busy, "tools/call", stuck);
        let end = async {
            harness.tools.wait_running(2).await;
            ping("2025-11-25", &busy).await;
            // Com as duas ocupadas, sai a usada há mais tempo.
            open().await;
            assert_eq!(ping("2025-03-26", &session).await, 404);
            harness.tools.release();
            harness.tools.release();
        };
        let (reply, ()) = tokio::join!(request, end);
        assert_eq!(reply.status(), 200);
    };
    let (reply, ()) = tokio::join!(harness.send(stuck_batch(&session)), limit);
    assert_eq!(reply.json().await.as_array().unwrap().len(), 3);
    eventually("o fim do lote", || !harness.is_busy(&session)).await;
}

/// 004 RF-16: o lote é uma chamada em andamento até o cliente ler tudo, também
/// entre um item e outro.
#[tokio::test(start_paused = true)]
async fn batch_that_waits_for_the_client_keeps_the_session() {
    let harness = Harness::with(&[("WLM_SESSION_TIMEOUT", "1m")]);
    let session = harness.open("2025-03-26").await;
    let read = json!({"uri": "wlm://resources/big.txt"});
    let batch = [1, 2].map(|id| message(json!(id), "resources/read", read.clone()));
    let batch = raw("2025-03-26", &session, json!(batch).to_string());
    let mut reply = harness.send(batch).await;
    reply.chunk().await.unwrap().unwrap();
    sleep(Duration::from_secs(300)).await;
    assert_eq!(harness.sessions(), 1);
    // Lido o resto, o prazo recomeça.
    reply.text().await;
    eventually("o fim do lote", || !harness.is_busy(&session)).await;
    sleep(Duration::from_secs(30)).await;
    assert_eq!(harness.sessions(), 1);
    sleep(Duration::from_secs(31)).await;
    assert_eq!(harness.sessions(), 0);
}

/// A sessão pode acabar entre a conferência dela e o registro da chamada.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_call_outlives_a_session_that_ends_at_the_same_time() {
    let harness = Harness::new();
    for round in 0..3000 {
        let session = harness.open("2025-03-26").await;
        let request = if round % 2 == 0 {
            stuck_batch(&session)
        } else {
            call(
                "2025-03-26",
                &session,
                "tools/call",
                json!({"name": "stuck"}),
            )
        };
        let end = without_body(Method::DELETE, &session);
        let [request, end] = [request, end].map(|request| {
            let service = Arc::clone(&harness.service);
            tokio::spawn(async move { service.handle(request).await.status().as_u16() })
        });
        assert_eq!(end.await.unwrap(), 204);
        let status = timeout(LIMIT, request).await.expect("a chamada ficou");
        assert!(matches!(status.unwrap(), 202 | 404));
        eventually("o fim da chamada", || !harness.is_busy(&session)).await;
    }
    assert_eq!((harness.tools.running(), harness.tools.finished()), (0, 0));
}

#[tokio::test]
async fn long_answers_are_sent_in_parts() {
    let harness = Harness::new();
    harness.server.set_max_file(1);
    let read = || {
        let params = json!({"uri": "wlm://resources/big.txt"});
        harness.call(MODERN, "", "resources/read", params)
    };
    let (text, parts) = read().await.text().await;
    assert!(parts >= 5, "{parts}");
    let answer: Value = serde_json::from_str(&text).unwrap();
    let content = answer["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(content.len(), 5 * PART_MAX);

    // Uma falha no meio interrompe a conexão: o cliente vê uma resposta cortada,
    // nunca um JSON errado.
    let mut reply = read().await;
    reply.chunk().await.unwrap().unwrap();
    harness.server.set_failing(true);
    let mut last = Ok(String::new());
    while let Some(chunk) = reply.chunk().await {
        last = chunk;
    }
    assert!(last.is_err());
    drop(reply);
    assert_eq!(harness.server.uses(), 0);
}

// --- HTTP+SSE ----------------------------------------------------------------

#[tokio::test]
async fn sse_goes_through_the_whole_cycle() {
    let harness = Harness::new();
    let mut connection = Connection::open(&harness, "/sse").await;
    assert_eq!(harness.server.uses(), 0);
    let params = json!({"protocolVersion": "2024-11-05"});
    let found = connection.call(&harness, "initialize", params).await;
    assert_eq!(found["result"]["instructions"], "Use with care");
    let notice = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    let reply = harness.send(connection.post(notice.to_string())).await;
    assert_eq!(reply.status(), 202);

    let params = json!({"name": "greet", "arguments": {"who": "you"}});
    let found = connection.call(&harness, "prompts/get", params).await;
    assert_eq!(found["result"]["messages"][0]["content"]["text"], "Hi, you");
    let found = connection
        .call(&harness, "tools/call", json!({"name": "echo"}))
        .await;
    assert_eq!(found["result"]["content"][0]["text"], "for 45.80.10.20");
    let params = json!({"uri": "wlm://resources/big.txt"});
    let found = connection.call(&harness, "resources/read", params).await;
    let text = found["result"]["contents"][0]["text"].as_str().unwrap();
    assert_eq!(text.len(), 5 * PART_MAX);
    // O erro com `id` também vai pela conexão.
    let found = connection.call(&harness, "x/y", json!({})).await;
    assert_eq!(
        (&found["id"], &found["error"]["code"]),
        (&json!(7), &json!(-32601))
    );

    harness.server.put_prompt(prompt("other"));
    let notice = connection.channel.message().await;
    assert_eq!(notice["method"], "notifications/prompts/list_changed");
    assert_eq!(harness.server.uses(), 0);
    harness.log.assert(&[
        "GET /sse demo - - - - Accepted",
        "POST /messages demo 2024-11-05 initialize - - Answered(Success)",
        "POST /messages demo 2024-11-05 - - - Accepted",
        "POST /messages demo 2024-11-05 prompts/get - greet Answered(Success)",
        "POST /messages demo 2024-11-05 tools/call - echo Answered(Success)",
        "POST /messages demo 2024-11-05 resources/read - wlm://resources/big.txt Answered(Success)",
        "POST /messages demo 2024-11-05 - x/y - Answered(Error(-32601))",
    ]);
}

#[tokio::test]
async fn sse_uses_the_negotiated_version() {
    let harness = Harness::new();
    let mut connection = Connection::open(&harness, "/sse").await;
    let params = json!({"protocolVersion": "2025-03-26"});
    let found = connection.call(&harness, "initialize", params).await;
    assert_eq!(found["result"]["protocolVersion"], "2025-03-26");
    harness.log.take();
    connection.call(&harness, "ping", json!({})).await;
    harness
        .log
        .assert(&["POST /messages demo 2025-03-26 ping - - Answered(Success)"]);
    // Nem assim há lotes neste transporte.
    let batch = json!([message(json!(1), "ping", json!({}))]).to_string();
    let reply = harness.send(connection.post(batch)).await;
    assert_eq!(reply.status(), 400);
}

#[tokio::test]
async fn sse_message_needs_a_known_connection() {
    let source = MemorySource::multi([("a", demo()), ("b", demo())]);
    let harness = Harness::build(demo(), source, &[]);
    let connection = Connection::open(&harness, "/a/sse").await;
    let (path, id) = connection.messages.split_once("?sessionId=").unwrap();
    assert_eq!((path, id.len()), ("/a/messages", 32));
    let ping = || message(json!(1), "ping", json!({})).to_string();
    let unknown = "0".repeat(32);
    for (path, expected) in [
        ("/a/messages".to_owned(), 400),
        ("/a/messages?session=1".to_owned(), 400),
        ("/a/messages?sessionId=".to_owned(), 404),
        (format!("/a/messages?sessionId={unknown}"), 404),
        (format!("/b/messages?sessionId={id}"), 404),
        (format!("/a/messages?x=1&sessionId={id}"), 202),
    ] {
        let mut request = connection.post(ping());
        *request.uri_mut() = path.parse().unwrap();
        assert_eq!(harness.send(request).await.status(), expected, "{path}");
    }
    // O identificador de um transporte não vale no outro.
    let mut request = call("2025-11-25", id, "ping", json!({}));
    *request.uri_mut() = "/a/mcp".parse().unwrap();
    assert_eq!(harness.send(request).await.status(), 404);

    let malformed = harness.send(connection.post("{")).await;
    assert_eq!(malformed.status(), 400);
    assert_eq!(malformed.json().await["error"]["code"], -32700);
    for (method, path, allowed) in [
        (Method::POST, "/a/sse", "GET"),
        (Method::GET, "/a/messages", "POST"),
    ] {
        let reply = harness.send(request_to(method, path)).await;
        assert_eq!(reply.status(), 405);
        assert_eq!(reply.header("allow"), Some(allowed));
    }
}

fn with_token(mut request: Request, token: &str) -> Request {
    let value = HeaderValue::try_from(format!("Bearer {token}")).unwrap();
    request.headers_mut().insert(header::AUTHORIZATION, value);
    request
}

/// 008 RF-21, nos três transportes. A troca não espera o cliente nem uma
/// requisição dele.
#[tokio::test]
async fn channels_end_when_their_token_is_no_longer_valid() {
    let token = |text| Some(Token::new(text).unwrap());
    let harness = Harness::with(&[("WLM_TOKEN", "global")]);
    harness.server.set_token(token("old"));
    let open = async |text: &str| {
        let filter = json!({"notifications": {"promptsListChanged": true}});
        let request = call(MODERN, "", "subscriptions/listen", filter);
        let mut listen = harness.send(with_token(request, text)).await;
        listen.message().await;
        let reply = harness.send(with_token(initialize("2025-11-25"), text));
        let reply = reply.await;
        let session = reply.header("mcp-session-id").unwrap();
        let channel = without_body(Method::GET, session);
        let channel = harness.send(with_token(channel, text)).await;
        let mut sse = harness.send(with_token(get("/sse"), text)).await;
        sse.chunk().await.unwrap().unwrap();
        [listen, channel, sse]
    };
    let mut old = open("old").await;
    let mut global = open("global").await;
    assert_eq!(harness.service.connections.len(), 2);

    // O aviso ainda não lido não chega a quem perdeu o acesso.
    harness.server.put_prompt(prompt("other"));
    harness.server.set_token(token("new"));
    let last = old[0].message().await;
    assert_eq!((&last["id"], last.get("method")), (&json!(7), None));
    for channel in &mut old {
        channel.assert_closed().await;
    }
    drop(old);
    assert_eq!(harness.service.connections.len(), 1);
    // A sessão não dá acesso sem o token e segue até vencer.
    assert_eq!(harness.sessions(), 2);

    harness.server.set_token(None);
    harness.server.set_availability(Availability::Unavailable);
    for channel in &mut global[..2] {
        let notice = channel.message().await;
        assert_eq!(notice["method"], "notifications/prompts/list_changed");
        assert!(channel.is_quiet().await);
    }
    assert!(global[2].is_quiet().await);
}

fn request_to(method: Method, path: &str) -> Request {
    request(method, path, &[], Body::empty())
}

/// 004, critério de aceite: o identificador não substitui o token.
#[tokio::test]
async fn sse_identifier_does_not_replace_the_token() {
    let harness = Harness::with(&[("WLM_TOKEN", "global")]);
    assert_eq!(harness.send(get("/sse")).await.status(), 401);
    let bearer = HeaderValue::from_static("Bearer global");
    let mut open = get("/sse");
    open.headers_mut()
        .insert(header::AUTHORIZATION, bearer.clone());
    let mut channel = harness.send(open).await;
    let first = channel.chunk().await.unwrap().unwrap();
    let messages = first.trim_end().rsplit_once(' ').unwrap().1.to_owned();
    let connection = Connection { channel, messages };
    let ping = message(json!(1), "ping", json!({})).to_string();
    let mut request = connection.post(ping.clone());
    assert_eq!(harness.send(connection.post(ping)).await.status(), 401);
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    assert_eq!(harness.send(request).await.status(), 202);
}

/// RF-24.
#[tokio::test]
async fn closing_the_sse_connection_ends_its_calls() {
    let harness = Harness::new();
    let connection = Connection::ready(&harness).await;
    let other = Connection::ready(&harness).await;
    let stuck = json!({"name": "stuck"});
    connection
        .start(&harness, 1, "tools/call", stuck.clone())
        .await;
    // Na fila, à espera de quem leia a conexão.
    connection.start(&harness, 2, "ping", json!({})).await;
    other.start(&harness, 1, "tools/call", stuck).await;
    harness.tools.wait_running(2).await;

    let ping = connection.post(message(json!(3), "ping", json!({})).to_string());
    drop(connection);
    harness.tools.wait_running(1).await;
    assert_eq!(harness.send(ping).await.status(), 404);
    assert_eq!(harness.service.connections.len(), 1);
    drop(other);
    harness.tools.wait_running(0).await;
    eventually("o servidor em uso", || harness.server.uses() == 0).await;
    assert_eq!(harness.service.connections.len(), 0);
    assert!(!harness.server.has_subscribers());
}

/// A conexão pode fechar enquanto o corpo da mensagem ainda chega.
#[tokio::test]
async fn sse_call_does_not_start_after_the_connection_closes() {
    let harness = Harness::new();
    let connection = Connection::ready(&harness).await;
    let (sender, receiver) = mpsc::channel(1);
    let post = harness.send(connection.post(Body::new(Trickle(receiver))));
    let close = async {
        sender.send(b" ".to_vec()).await.unwrap();
        while sender.capacity() == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        drop(connection);
        let body = message(json!(1), "tools/call", json!({"name": "echo"}));
        sender.send(body.to_string().into_bytes()).await.unwrap();
        drop(sender);
    };
    let (reply, ()) = tokio::join!(post, close);
    assert_eq!(reply.status(), 404);
    assert_eq!(harness.tools.finished(), 0);
}

#[tokio::test]
async fn sse_calls_can_be_cancelled() {
    let harness = Harness::new();
    let mut connection = Connection::ready(&harness).await;
    connection
        .start(&harness, 1, "tools/call", json!({"name": "stuck"}))
        .await;
    connection.start(&harness, 2, "ping", json!({})).await;
    harness.tools.wait_running(1).await;
    for id in [1, 2] {
        let reply = harness.send(connection.post(cancelled(id))).await;
        assert_eq!(reply.status(), 202);
    }
    harness.tools.wait_running(0).await;
    // Nenhuma das duas é respondida.
    let found = connection.call(&harness, "ping", json!({})).await;
    assert_eq!(found["id"], 7);
    assert!(connection.channel.is_quiet().await);
}

/// Uma tool demorada não segura as demais respostas.
#[tokio::test]
async fn sse_answers_other_requests_during_a_tool() {
    let harness = Harness::new();
    let mut connection = Connection::ready(&harness).await;
    connection
        .start(&harness, 1, "tools/call", json!({"name": "stuck"}))
        .await;
    let found = connection.call(&harness, "ping", json!({})).await;
    assert_eq!(found["id"], 7);
    harness.tools.release();
    assert_eq!(connection.channel.message().await["id"], 1);
}

/// Quem não lê a conexão não acumula respostas, e as requisições têm um teto.
#[tokio::test]
async fn sse_limits_the_pending_requests() {
    let harness = Harness::new();
    let mut connection = Connection::ready(&harness).await;
    // O lugar só é liberado quando a resposta seguinte é pedida.
    assert!(connection.channel.is_quiet().await);
    let params = json!({"uri": "wlm://resources/big.txt"});
    for id in 0..32 {
        connection
            .start(&harness, id, "resources/read", params.clone())
            .await;
    }
    let more = message(json!(99), "ping", json!({})).to_string();
    let reply = harness.send(connection.post(more.clone())).await;
    assert_eq!(reply.status(), 503);
    // Nada foi lido enquanto o cliente não pede.
    harness
        .log
        .assert(&["POST /messages demo 2024-11-05 - - - Refused(503)"]);
    for id in 0..32 {
        assert_eq!(connection.channel.message().await["id"], id);
    }
    assert!(connection.channel.is_quiet().await);
    let reply = harness.send(connection.post(more)).await;
    assert_eq!(reply.status(), 202);
    assert_eq!(connection.channel.message().await["id"], 99);
    assert_eq!(harness.server.uses(), 0);
}

/// RF-29: teto de bytes das requisições, por conexão e no processo.
#[tokio::test]
async fn sse_limits_the_bytes_of_pending_requests() {
    let harness = Harness::new();
    let ping = |size: usize| {
        let mut body = message(json!(1), "ping", json!({}))
            .to_string()
            .into_bytes();
        body.resize(size, b' ');
        body
    };
    let mut open = Vec::new();
    let mut accepted = 0;
    for _ in 0..5 {
        let mut connection = Connection::ready(&harness).await;
        assert!(connection.channel.is_quiet().await);
        // Uma requisição pequena sempre cabe em uma conexão livre.
        connection.start(&harness, 0, "ping", json!({})).await;
        loop {
            let reply = harness.send(connection.post(ping(200 * 1024))).await;
            if reply.status() != 202 {
                assert_eq!(reply.status(), 503);
                assert_eq!(reply.header("retry-after"), Some("5"));
                break;
            }
            accepted += 1;
        }
        open.push(connection);
    }
    // 5 por conexão, até faltar espaço no processo.
    assert_eq!(accepted, 20);
    // Nada disso ocupa o teto dos corpos do outro transporte.
    assert_eq!(harness.service.bodies.free(), 8 * BODY_MAX);
    for connection in &mut open[..4] {
        for _ in 0..6 {
            connection.channel.message().await;
        }
        assert!(connection.channel.is_quiet().await);
    }
    // O maior corpo aceito cabe em uma conexão sem outro pendente.
    let reply = harness.send(open[0].post(ping(BODY_MAX))).await;
    assert_eq!(reply.status(), 202);
    drop(open);
    assert_eq!(harness.service.connections.free(), [4 * BODY_MAX; 2]);
}

/// RF-29: a tool só começa quando a resposta dela tem lugar.
#[tokio::test]
async fn sse_tools_wait_for_the_client_to_read() {
    let harness = Harness::new();
    let mut connection = Connection::ready(&harness).await;
    assert!(connection.channel.is_quiet().await);
    let large = json!({"name": "large"});
    for id in 0..32 {
        connection
            .start(&harness, id, "tools/call", large.clone())
            .await;
    }
    sleep(Duration::from_millis(50)).await;
    // 1,5 MiB, com 171 KiB cada antes de terminar e cerca de 130 KiB depois.
    let finished = harness.tools.finished();
    assert!((8..=11).contains(&finished), "{finished}");
    // Outro cliente não é afetado.
    let mut other = Connection::ready(&harness).await;
    let found = other.call(&harness, "tools/call", large).await;
    assert_eq!(found["result"]["isError"], false);

    let mut ids = Vec::new();
    for _ in 0..32 {
        let found = connection.channel.message().await;
        assert_eq!(found["result"]["isError"], false);
        ids.push(found["id"].as_i64().unwrap());
    }
    ids.sort_unstable();
    assert_eq!(ids, Vec::from_iter(0..32));
    drop((connection, other));
    assert_eq!(harness.service.connections.free(), [4 * BODY_MAX; 2]);
}

/// RF-29: o que espera o cliente nunca ocupa mais do que foi reservado, mesmo com
/// as duas saídas no máximo (006 RF-16) e todo o texto com escapes.
#[tokio::test]
async fn sse_tools_never_hold_more_than_their_space() {
    for limit in [1024, 19 * 1024, 128 * 1024, 512 * 1024] {
        let harness = Harness::new();
        harness.server.set_limits(crate::content::model::Limits {
            tool_timeout: LIMIT,
            tool_max_output: limit,
        });
        let mut connection = Connection::ready(&harness).await;
        assert!(connection.channel.is_quiet().await);
        for id in 0..12 {
            connection
                .start(&harness, id, "tools/call", json!({"name": "worst"}))
                .await;
        }
        // As que couberem reservam juntas, antes de qualquer uma terminar.
        sleep(Duration::from_millis(50)).await;
        let finished = harness.tools.running();
        assert!(finished > 0);
        harness.tools.0.gate.add_permits(finished);
        eventually("tools terminadas", || harness.tools.finished() == finished).await;
        sleep(Duration::from_millis(50)).await;
        let text = max_text(limit);
        if text > PART_MAX {
            // Nenhuma foi entregue inteira: todas ainda ocupam o próprio texto.
            let held = 4 * BODY_MAX - harness.service.connections.free()[1];
            assert!(held >= finished * text, "{limit}: {held} for {finished}");
            assert!(held <= 1536 * 1024, "{limit}: {held} for {finished}");
        }
        harness.tools.0.gate.add_permits(12 - finished);
        for _ in 0..12 {
            let found = connection.channel.message().await;
            let found = found["result"]["content"][0]["text"].as_str().unwrap();
            assert!(found.len() == text && found.bytes().all(|byte| byte == 1));
        }
        drop(connection);
        assert_eq!(harness.service.connections.free(), [4 * BODY_MAX; 2]);
    }
}

/// Se os outros clientes ocupam tudo, a espera tem prazo e termina em erro.
#[tokio::test(start_paused = true)]
async fn sse_tool_without_space_is_answered_with_an_error() {
    let harness = Harness::new();
    let mut stalled = Vec::new();
    for _ in 0..40 {
        let mut connection = Connection::ready(&harness).await;
        assert!(connection.channel.is_quiet().await);
        connection
            .start(&harness, 1, "tools/call", json!({"name": "large"}))
            .await;
        stalled.push(connection);
    }
    let mut connection = Connection::ready(&harness).await;
    sleep(Duration::from_secs(1)).await;
    let finished = harness.tools.finished();
    harness.log.take();
    let echo = json!({"name": "echo"});
    connection
        .start(&harness, 1, "tools/call", echo.clone())
        .await;
    connection.start(&harness, 2, "ping", json!({})).await;
    // O resto da conexão continua.
    assert_eq!(connection.channel.message().await["id"], 2);
    // Só comentários, até o prazo vencer.
    for _ in 0..2 {
        assert_eq!(connection.channel.chunk().await.unwrap().unwrap(), ":\n\n");
    }
    sleep(Duration::from_secs(5)).await;
    let found = connection.channel.message().await;
    assert_eq!(
        (&found["id"], &found["error"]["code"]),
        (&json!(1), &json!(-32603))
    );
    assert_eq!(harness.tools.finished(), finished);
    let expected = "POST /messages demo 2024-11-05 tools/call - echo Answered(Error(-32603))";
    assert!(harness.log.take().iter().any(|line| line == expected));

    drop(stalled);
    let found = connection.call(&harness, "tools/call", echo).await;
    assert_eq!(found["result"]["isError"], false);
}

#[tokio::test(start_paused = true)]
async fn sse_connection_receives_comments_and_ends_with_the_server() {
    let harness = Harness::new();
    let mut connection = Connection::open(&harness, "/sse").await;
    let started = Instant::now();
    // Antes do `initialize`, os avisos não interessam.
    harness.server.put_prompt(prompt("other"));
    for seconds in [15, 30] {
        let comment = connection.channel.chunk().await.unwrap().unwrap();
        assert_eq!(comment, ":\n\n");
        assert_eq!(started.elapsed().as_secs(), seconds);
    }
    harness.server.set_availability(Availability::Removed);
    connection.channel.assert_closed().await;
    drop(connection);
    assert_eq!(harness.service.connections.len(), 0);
}

#[tokio::test]
async fn sse_shutdown_waits_only_for_pending_requests() {
    let harness = Harness::new();
    let mut idle = Connection::ready(&harness).await;
    let mut busy = Connection::ready(&harness).await;
    busy.start(&harness, 1, "tools/call", json!({"name": "stuck"}))
        .await;
    harness.tools.wait_running(1).await;
    harness.trigger.start();
    idle.channel.assert_closed().await;
    assert!(busy.channel.is_quiet().await);
    harness.tools.release();
    assert_eq!(busy.channel.message().await["id"], 1);
    busy.channel.assert_closed().await;
}

/// Sem isso, o cliente esperaria uma resposta que nunca viria.
#[tokio::test]
async fn panic_in_a_tool_closes_the_sse_connection() {
    let harness = Harness::new();
    let mut connection = Connection::ready(&harness).await;
    connection
        .start(&harness, 1, "tools/call", json!({"name": "panics"}))
        .await;
    let chunk = timeout(LIMIT, connection.channel.chunk()).await.unwrap();
    assert!(chunk.unwrap().is_err());
    assert!(connection.channel.chunk().await.is_none());
    drop(connection);
    assert_eq!(harness.service.connections.len(), 0);
}
