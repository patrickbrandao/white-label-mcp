//! Cliente MCP dos testes. Monta cada mensagem à mão, a partir da especificação,
//! para que um teste também possa enviar o que um cliente correto não enviaria.
//!
//! - [`Endpoint`]: um servidor MCP. [`Endpoint::call`] é uma requisição da
//!   versão 2026-07-28, que não tem sessão.
//! - [`Session`]: Streamable HTTP das versões com `initialize`.
//! - [`Sse`]: HTTP+SSE da versão 2024-11-05.
//! - [`Client`]: qualquer uma delas, para testes que valem em todas.

use std::{collections::VecDeque, time::Duration};

use reqwest::{
    Method, Response, StatusCode,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::LIMIT;

pub const MODERN: &str = "2026-07-28";
/// Versões com `initialize` no Streamable HTTP, da mais antiga à mais nova.
pub const LEGACY: [&str; 3] = ["2025-03-26", "2025-06-18", "2025-11-25"];
pub const HTTP_SSE: &str = "2024-11-05";
/// Todas as versões atendidas, em qualquer transporte.
pub const ALL_VERSIONS: [&str; 5] = [HTTP_SSE, LEGACY[0], LEGACY[1], LEGACY[2], MODERN];

pub const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub const META_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
pub const META_SERVER: &str = "io.modelcontextprotocol/serverInfo";
pub const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
/// Recurso inexistente, nas versões com `initialize`.
pub const RESOURCE_NOT_FOUND: i64 = -32002;
pub const HEADER_MISMATCH: i64 = -32020;
pub const UNSUPPORTED_VERSION: i64 = -32022;

const VERSION: &str = "mcp-protocol-version";
const SESSION: &str = "mcp-session-id";

/// Um servidor MCP: o endereço sem `/mcp`, `/sse` ou `/messages` no fim, e os
/// cabeçalhos que vão em todas as requisições.
#[derive(Clone)]
pub struct Endpoint {
    http: reqwest::Client,
    base: String,
    headers: HeaderMap,
}

impl Endpoint {
    pub fn new(base: String) -> Self {
        // Sem prazo total, que cortaria os canais de avisos: cada espera tem o
        // próprio. Redirecionamento nunca é esperado.
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        Self {
            http,
            base,
            headers: HeaderMap::new(),
        }
    }

    /// O mesmo servidor, com um cabeçalho a mais em todas as requisições.
    pub fn with(&self, name: &str, value: &str) -> Self {
        let mut endpoint = self.clone();
        set(&mut endpoint.headers, name, value);
        endpoint
    }

    pub fn token(&self, token: &str) -> Self {
        self.with("authorization", &format!("Bearer {token}"))
    }

    /// Requisição HTTP qualquer. `path` começa com barra.
    pub fn http(&self, method: Method, path: &str) -> Request {
        Request {
            endpoint: self.clone(),
            method,
            url: format!("{}{path}", self.base),
            headers: self.headers.clone(),
            body: None,
        }
    }

    /// POST em `/mcp` sem nenhum cabeçalho de versão, método ou sessão.
    pub fn post(&self, body: impl Into<Body>) -> Request {
        self.http(Method::POST, "/mcp")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body)
    }

    /// Requisição completa e correta da versão 2026-07-28.
    pub fn call(&self, method: &str, params: Value) -> Request {
        self.call_with_id(json!(1), method, params)
    }

    pub fn call_with_id(&self, id: Value, method: &str, mut params: Value) -> Request {
        let name = ["name", "uri"].map(|key| params[key].as_str().map(str::to_owned));
        params["_meta"] = json!({
            META_VERSION: MODERN,
            "io.modelcontextprotocol/clientInfo": {"name": "wlm-test", "version": "1.0.0"},
            META_CAPABILITIES: {},
        });
        let request = self
            .post(message(id, method, params))
            .header(VERSION, MODERN)
            .header("mcp-method", method);
        match name.into_iter().flatten().next() {
            Some(name) if matches!(method, "tools/call" | "prompts/get" | "resources/read") => {
                request.header("mcp-name", &name)
            }
            _ => request,
        }
    }

    /// Todos os itens de `<kind>/list`, seguindo as páginas.
    pub async fn list(&self, kind: &str) -> Vec<Value> {
        Client::Modern(self.clone()).list(kind).await
    }

    /// Abre `subscriptions/listen` e confere que a primeira mensagem é a
    /// confirmação, que é devolvida.
    pub async fn listen(&self, id: Value, notifications: Value) -> (Events, Value) {
        let params = json!({"notifications": notifications});
        let request = self.call_with_id(id.clone(), "subscriptions/listen", params);
        let mut events = request.events().await;
        let first = events.message().await;
        assert_eq!(
            first["method"], "notifications/subscriptions/acknowledged",
            "{first}"
        );
        assert_eq!(first["params"]["_meta"][META_SUBSCRIPTION], id, "{first}");
        (events, first)
    }

    /// `initialize`, sem o cabeçalho de versão, que só existe depois dele.
    pub fn initialize(&self, version: &str) -> Request {
        self.post(message(json!(1), "initialize", initialize_params(version)))
    }
}

pub fn initialize_params(version: &str) -> Value {
    json!({
        "protocolVersion": version,
        "capabilities": {},
        "clientInfo": {"name": "wlm-test", "version": "1.0.0"},
    })
}

/// Requisição JSON-RPC.
pub fn message(id: Value, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

pub fn notification(method: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": method})
}

fn set(headers: &mut HeaderMap, name: &str, value: &str) {
    headers.insert(
        HeaderName::from_bytes(name.as_bytes()).unwrap(),
        HeaderValue::from_str(value).unwrap(),
    );
}

/// Corpo de uma requisição: JSON ou bytes quaisquer.
pub enum Body {
    Json(Value),
    Raw(Vec<u8>),
}

impl From<Value> for Body {
    fn from(value: Value) -> Self {
        Self::Json(value)
    }
}

impl From<Vec<u8>> for Body {
    fn from(bytes: Vec<u8>) -> Self {
        Self::Raw(bytes)
    }
}

/// Requisição em montagem, que o teste pode alterar antes do envio.
pub struct Request {
    endpoint: Endpoint,
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Option<Body>,
}

impl Request {
    /// Acrescenta ou troca um cabeçalho.
    pub fn header(mut self, name: &str, value: &str) -> Self {
        set(&mut self.headers, name, value);
        self
    }

    /// Repete um cabeçalho, sem retirar o anterior.
    pub fn also(mut self, name: &'static str, value: &str) -> Self {
        let value = HeaderValue::from_str(value).unwrap();
        self.headers.append(name, value);
        self
    }

    pub fn without(mut self, name: &str) -> Self {
        assert!(self.headers.remove(name).is_some(), "{name} já não ia");
        self
    }

    pub fn body(mut self, body: impl Into<Body>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// Troca um campo do `_meta` da requisição; `null` o retira.
    pub fn meta(mut self, key: &str, value: Value) -> Self {
        let Some(Body::Json(body)) = &mut self.body else {
            panic!("a requisição não tem corpo JSON");
        };
        let meta = body["params"]["_meta"].as_object_mut().unwrap();
        if value.is_null() {
            meta.remove(key);
        } else {
            meta.insert(key.to_owned(), value);
        }
        self
    }

    /// Envia e espera só os cabeçalhos da resposta.
    pub async fn open(self) -> Response {
        let request = self.endpoint.http.request(self.method, &self.url);
        let request = request.headers(self.headers);
        let request = match self.body {
            None => request,
            Some(Body::Json(value)) => request.body(value.to_string()),
            Some(Body::Raw(bytes)) => request.body(bytes),
        };
        let response = timeout(LIMIT, request.send()).await;
        response.expect("sem resposta no prazo").unwrap()
    }

    pub async fn send(self) -> Reply {
        let id = match &self.body {
            Some(Body::Json(value)) => value.get("id").cloned(),
            _ => None,
        };
        let response = self.open().await;
        let (status, headers) = (response.status(), response.headers().clone());
        let body = timeout(LIMIT, response.bytes()).await;
        let body = body.expect("a resposta não terminou no prazo").unwrap();
        Reply {
            status,
            headers,
            body: String::from_utf8(body.into()).unwrap(),
            id,
        }
    }

    /// Envia e devolve o canal de eventos aberto pela resposta.
    pub async fn events(self) -> Events {
        let response = self.open().await;
        let status = response.status();
        if status != StatusCode::OK {
            panic!("{status} no lugar do canal: {:?}", response.text().await);
        }
        assert_event_stream(response.headers());
        Events::new(response)
    }
}

/// 004 RF-05.
fn assert_event_stream(headers: &HeaderMap) {
    let kind = headers["content-type"].to_str().unwrap();
    assert!(kind.starts_with("text/event-stream"), "{kind}");
    assert_eq!(headers["x-accel-buffering"], "no");
}

/// Resposta completa.
#[derive(Debug)]
pub struct Reply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: String,
    /// Identificador da requisição, se ela foi uma só mensagem.
    id: Option<Value>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|value| value.to_str().unwrap())
    }

    /// As mensagens da resposta, em JSON ou SSE, juntas ou separadas.
    pub fn messages(&self) -> Vec<Value> {
        let kind = self.header("content-type").unwrap_or_default();
        let parts = if kind.starts_with("text/event-stream") {
            assert_event_stream(&self.headers);
            let mut parser = Parser::default();
            parser.push(self.body.as_bytes());
            let events = std::iter::from_fn(|| parser.events.pop_front());
            events.map(|e| e.data).filter(|d| !d.is_empty()).collect()
        } else {
            assert!(kind.starts_with("application/json"), "{self:#?}");
            vec![self.body.clone()]
        };
        let mut messages = Vec::new();
        for part in parts {
            match serde_json::from_str(&part).unwrap() {
                Value::Array(items) => messages.extend(items),
                item => messages.push(item),
            }
        }
        for message in &messages {
            assert_eq!(message["jsonrpc"], "2.0", "{message}");
        }
        messages
    }

    /// A única mensagem da resposta.
    pub fn message(&self) -> Value {
        let mut messages = self.messages();
        assert_eq!(messages.len(), 1, "{self:#?}");
        messages.remove(0)
    }

    pub fn result(&self) -> Value {
        assert_eq!(self.status, 200, "{self:#?}");
        let mut message = self.message();
        assert_eq!(Some(&message["id"]), self.id.as_ref(), "{self:#?}");
        assert!(message["result"].is_object(), "{self:#?}");
        message["result"].take()
    }

    /// O erro JSON-RPC, com qualquer código HTTP.
    pub fn error(&self) -> Value {
        let mut message = self.message();
        assert!(message.get("result").is_none(), "{self:#?}");
        assert!(message["error"]["message"].is_string(), "{self:#?}");
        message["error"].take()
    }

    pub fn assert_error(&self, status: u16, code: i64) {
        assert_eq!(self.status, status, "{self:#?}");
        assert_eq!(self.error()["code"], code, "{self:#?}");
    }

    /// 202 sem corpo, resposta a uma notificação.
    pub fn assert_accepted(&self) {
        assert_eq!(self.status, 202, "{self:#?}");
        assert_eq!(self.body, "");
    }
}

/// Evento SSE.
#[derive(Debug, PartialEq, Eq)]
pub struct Event {
    pub name: String,
    pub data: String,
}

/// Separa o texto recebido em eventos.
#[derive(Default)]
struct Parser {
    /// Linha ainda sem o fim.
    line: Vec<u8>,
    name: String,
    data: Option<String>,
    events: VecDeque<Event>,
    comments: usize,
}

impl Parser {
    fn push(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if *byte == b'\n' {
                let line = String::from_utf8(std::mem::take(&mut self.line)).unwrap();
                self.take_line(line.strip_suffix('\r').unwrap_or(&line));
            } else {
                self.line.push(*byte);
            }
        }
    }

    fn take_line(&mut self, line: &str) {
        if line.is_empty() {
            let name = std::mem::take(&mut self.name);
            // Sem `data`, a norma do SSE descarta o evento.
            if let Some(data) = self.data.take() {
                let name = if name.is_empty() {
                    "message".into()
                } else {
                    name
                };
                self.events.push_back(Event { name, data });
            }
            return;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "" => self.comments += 1,
            "event" => value.clone_into(&mut self.name),
            "data" => match &mut self.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                None => self.data = Some(value.to_owned()),
            },
            _ => {}
        }
    }
}

/// Canal de eventos aberto. Sair de escopo fecha a conexão.
pub struct Events {
    response: Response,
    parser: Parser,
    ended: bool,
}

impl Events {
    fn new(response: Response) -> Self {
        Self {
            response,
            parser: Parser::default(),
            ended: false,
        }
    }

    /// Próximo evento; `None` quando o servidor fecha o canal.
    pub async fn next(&mut self) -> Option<Event> {
        let next = timeout(LIMIT, self.receive()).await;
        next.expect("nenhum evento no prazo")
    }

    async fn receive(&mut self) -> Option<Event> {
        loop {
            if let Some(event) = self.parser.events.pop_front() {
                return Some(event);
            }
            if self.ended {
                return None;
            }
            self.read().await;
        }
    }

    async fn read(&mut self) {
        match self.response.chunk().await {
            Ok(Some(bytes)) => self.parser.push(&bytes),
            Ok(None) | Err(_) => self.ended = true,
        }
    }

    /// Próxima mensagem JSON-RPC.
    pub async fn message(&mut self) -> Value {
        loop {
            let event = self.next().await.expect("o canal foi fechado");
            assert_eq!(event.name, "message", "{event:?}");
            // 2025-11-25: evento sem dados, só para o cliente poder reconectar.
            if !event.data.is_empty() {
                let message: Value = serde_json::from_str(&event.data).unwrap();
                assert_eq!(message["jsonrpc"], "2.0", "{message}");
                return message;
            }
        }
    }

    /// Espera o aviso `method`, que deve ser a próxima mensagem.
    pub async fn notice(&mut self, method: &str) -> Value {
        let message = self.message().await;
        assert_eq!(message["method"], method, "{message}");
        assert!(message.get("id").is_none(), "{message}");
        message
    }

    /// Confere que nada chega durante `time`.
    pub async fn assert_silent(&mut self, time: Duration) {
        if let Ok(event) = timeout(time, self.receive()).await {
            panic!("evento inesperado: {event:?}");
        }
    }

    /// Espera o servidor fechar o canal, sem outra mensagem.
    pub async fn assert_closed(&mut self) {
        assert_eq!(self.next().await, None);
    }

    /// Espera a próxima linha de comentário.
    pub async fn comment(&mut self, limit: Duration) {
        let before = self.parser.comments;
        let wait = async {
            while self.parser.comments == before {
                assert!(!self.ended, "o canal foi fechado");
                self.read().await;
            }
        };
        timeout(limit, wait).await.expect("sem comentário no prazo");
    }
}

/// Sessão no Streamable HTTP das versões com `initialize`.
#[derive(Clone)]
pub struct Session {
    pub endpoint: Endpoint,
    pub id: String,
    pub version: &'static str,
    /// Resultado de `initialize`.
    pub info: Value,
}

impl Session {
    pub async fn open(endpoint: &Endpoint, version: &'static str) -> Self {
        let reply = endpoint.initialize(version).send().await;
        let info = reply.result();
        assert_eq!(info["protocolVersion"], version, "{info}");
        let id = reply.header(SESSION).expect("sem Mcp-Session-Id");
        let session = Self {
            endpoint: endpoint.clone(),
            id: id.to_owned(),
            version,
            info,
        };
        let initialized = notification("notifications/initialized");
        session.post(initialized).send().await.assert_accepted();
        session
    }

    /// Acrescenta os cabeçalhos da sessão.
    pub fn attach(&self, request: Request) -> Request {
        request
            .header(SESSION, &self.id)
            .header(VERSION, self.version)
    }

    pub fn post(&self, body: impl Into<Body>) -> Request {
        self.attach(self.endpoint.post(body))
    }

    pub fn call(&self, method: &str, params: Value) -> Request {
        self.post(message(json!(7), method, params))
    }

    /// `GET`, que abre o canal de avisos.
    pub fn get(&self) -> Request {
        let request = self.endpoint.http(Method::GET, "/mcp");
        self.attach(request.header("accept", "text/event-stream"))
    }

    pub fn delete(&self) -> Request {
        self.attach(self.endpoint.http(Method::DELETE, "/mcp"))
    }

    /// Se a sessão ainda existe. Conta como uso.
    pub async fn is_alive(&self) -> bool {
        let reply = self.call("ping", json!({})).send().await;
        if reply.status == 404 {
            return false;
        }
        assert_eq!(reply.result(), json!({}));
        true
    }
}

/// Conexão HTTP+SSE.
pub struct Sse {
    endpoint: Endpoint,
    pub events: Events,
    /// O que veio no evento `endpoint`.
    pub messages: String,
    /// Avisos que chegaram enquanto se esperava uma resposta.
    notices: VecDeque<Value>,
    next_id: u64,
}

impl Sse {
    pub async fn open(endpoint: &Endpoint) -> Self {
        let request = endpoint
            .http(Method::GET, "/sse")
            .header("accept", "text/event-stream");
        let mut events = request.events().await;
        let first = events.next().await.expect("o canal foi fechado");
        assert_eq!(first.name, "endpoint");
        Self {
            endpoint: endpoint.clone(),
            events,
            messages: first.data,
            notices: VecDeque::new(),
            next_id: 1,
        }
    }

    /// Abre e completa o `initialize`, cujo resultado é devolvido.
    pub async fn connect(endpoint: &Endpoint) -> (Self, Value) {
        let mut sse = Self::open(endpoint).await;
        let info = sse.request("initialize", initialize_params(HTTP_SSE)).await;
        let info = info.unwrap();
        assert_eq!(info["protocolVersion"], HTTP_SSE, "{info}");
        let initialized = notification("notifications/initialized");
        assert_eq!(sse.post(initialized).send().await.status, 202);
        (sse, info)
    }

    /// POST na URL de mensagens, resolvida como um cliente faria.
    pub fn post(&self, body: impl Into<Body>) -> Request {
        let page = reqwest::Url::parse(&format!("{}/sse", self.endpoint.base)).unwrap();
        let mut request = self.endpoint.http(Method::POST, "");
        request.url = page.join(&self.messages).unwrap().into();
        request
            .header("content-type", "application/json")
            .body(body)
    }

    /// Envia uma requisição e espera a resposta, que chega pela conexão.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = json!(self.next_id);
        self.next_id += 1;
        let reply = self.post(message(id.clone(), method, params)).send().await;
        assert_eq!(reply.status, 202, "{reply:#?}");
        let mut message = loop {
            let message = self.events.message().await;
            if message.get("id").is_some() {
                break message;
            }
            self.notices.push_back(message);
        };
        assert_eq!(message["id"], id, "{message}");
        match message.get("error") {
            Some(_) => Err(message["error"].take()),
            None => Ok(message["result"].take()),
        }
    }

    /// Espera o aviso `method`, que deve ser o próximo.
    pub async fn notice(&mut self, method: &str) {
        match self.notices.pop_front() {
            Some(notice) => assert_eq!(notice["method"], method, "{notice}"),
            None => {
                self.events.notice(method).await;
            }
        }
    }
}

/// Cliente de qualquer versão atendida.
pub enum Client {
    Modern(Endpoint),
    Session(Session),
    Sse(Box<Sse>),
}

impl Client {
    /// Um cliente de cada versão.
    pub async fn every(endpoint: &Endpoint) -> Vec<Self> {
        let mut clients = Vec::new();
        for version in ALL_VERSIONS {
            clients.push(match version {
                MODERN => Self::Modern(endpoint.clone()),
                HTTP_SSE => Self::Sse(Box::new(Sse::connect(endpoint).await.0)),
                version => Self::Session(Session::open(endpoint, version).await),
            });
        }
        clients
    }

    pub fn version(&self) -> &'static str {
        match self {
            Self::Modern(_) => MODERN,
            Self::Session(session) => session.version,
            Self::Sse(_) => HTTP_SSE,
        }
    }

    /// O resultado ou o erro JSON-RPC.
    pub async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let reply = match self {
            Self::Modern(endpoint) => endpoint.call(method, params).send().await,
            Self::Session(session) => session.call(method, params).send().await,
            Self::Sse(sse) => return sse.request(method, params).await,
        };
        match reply.message().get("error") {
            Some(_) => Err(reply.error()),
            None => Ok(reply.result()),
        }
    }

    /// Todos os itens de `<kind>/list`, seguindo as páginas.
    pub async fn list(&mut self, kind: &str) -> Vec<Value> {
        self.pages(kind).await.concat()
    }

    pub async fn pages(&mut self, kind: &str) -> Vec<Vec<Value>> {
        let mut pages = Vec::new();
        let mut params = json!({});
        loop {
            let mut result = self
                .request(&format!("{kind}/list"), params)
                .await
                .unwrap_or_else(|error| panic!("{kind}/list: {error}"));
            let Value::Array(items) = result[kind].take() else {
                panic!("resposta sem `{kind}`: {result}");
            };
            pages.push(items);
            match result.get("nextCursor") {
                Some(cursor) => params = json!({"cursor": cursor}),
                None => return pages,
            }
            assert!(pages.len() < 10_000, "a paginação não termina");
        }
    }

    /// Texto da única mensagem de um prompt.
    pub async fn prompt(&mut self, name: &str, arguments: Value) -> Result<String, Value> {
        let params = json!({"name": name, "arguments": arguments});
        let mut result = self.request("prompts/get", params).await?;
        let messages = result["messages"].as_array_mut().unwrap();
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0]["role"], "user");
        assert_eq!(messages[0]["content"]["type"], "text");
        match messages[0]["content"]["text"].take() {
            Value::String(text) => Ok(text),
            other => panic!("texto esperado: {other}"),
        }
    }

    /// O único item de `contents` de um resource, com a URI já conferida.
    pub async fn read(&mut self, uri: &str) -> Result<Value, Value> {
        let mut result = self.request("resources/read", json!({"uri": uri})).await?;
        let contents = result["contents"].as_array_mut().unwrap();
        assert_eq!(contents.len(), 1, "{contents:?}");
        assert_eq!(contents[0]["uri"], uri);
        Ok(contents[0].take())
    }

    /// Texto de um resource.
    pub async fn text(&mut self, uri: &str) -> Result<String, Value> {
        let content = self.read(uri).await?;
        assert!(content.get("blob").is_none(), "{uri} veio em `blob`");
        Ok(content["text"].as_str().unwrap().to_owned())
    }

    /// Resultado de uma tool, inclusive o que indica falha dela.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value, Value> {
        let params = json!({"name": name, "arguments": arguments});
        self.request("tools/call", params).await
    }

    /// Código do erro de recurso inexistente nesta versão (007 RF-10).
    pub fn not_found(&self) -> i64 {
        match self {
            Self::Modern(_) => INVALID_PARAMS,
            _ => RESOURCE_NOT_FOUND,
        }
    }
}

/// Valores de `key` em uma lista de itens.
pub fn values<'a>(items: &'a [Value], key: &str) -> Vec<&'a str> {
    let text = |item: &'a Value| item[key].as_str().unwrap_or_else(|| panic!("{item}"));
    items.iter().map(text).collect()
}
