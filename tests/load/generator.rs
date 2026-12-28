//! Gerador do teste de carga (specs/010-qualidade-e-observabilidade.md, RF-09 a
//! RF-12). Quem o compila, roda e julga os números é run.sh.
//!
//! Uso: generator content <pasta>
//!      generator run <host:porta> <cliente> <fase> <segundos> [taxa]
//!      generator endurance-...: o teste de resistência, em endurance.rs
//!
//! `content` escreve a pasta que o servidor publica: o gerador conhece cada item
//! e sabe o que esperar da resposta. `run` abre os clientes, mede uma fase e
//! escreve o resultado em JSON na saída padrão.
//!
//! Clientes:
//! - `stateless`: 2026-07-28, sem sessão;
//! - `session`: 2025-11-25, com sessão e o canal de avisos aberto, como faz o
//!   SDK oficial;
//! - `http-sse`: 2024-11-05, com as respostas pela conexão SSE.
//!
//! Fases:
//! - `fixed`: a hora de cada requisição é sorteada antes, e a latência conta
//!   dessa hora. Se o servidor atrasa, a espera das requisições seguintes entra na
//!   medida (correção da omissão coordenada);
//! - `max`: cada cliente envia uma requisição assim que recebe a resposta da
//!   anterior;
//! - `tools`: como `fixed`, só com chamadas de uma tool curta.
//!
//! Só usa a biblioteca padrão, para não trazer dependências ao projeto. Cada
//! cliente é uma thread com sockets bloqueantes, e toda resposta é comparada,
//! byte a byte, com a primeira do mesmo item, que tem o conteúdo conferido.

mod endurance;

use std::{
    env, fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream, ToSocketAddrs},
    path::Path,
    process::ExitCode,
    sync::{Arc, Barrier, OnceLock},
    thread,
    time::{Duration, Instant},
};

const CLIENTS: usize = 200;
/// Requisições de cada cliente antes da medição.
const WARM_UP: usize = 5;
/// Uma resposta mais lenta que isso é erro. Também é quanto a fase de taxa fixa
/// espera, depois do fim previsto, por clientes atrasados.
const TIMEOUT: Duration = Duration::from_secs(10);
const STACK: usize = 256 * 1024;

type Result<T, E = String> = std::result::Result<T, E>;

fn main() -> ExitCode {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match arguments[..] {
        ["content", folder] => write_content(Path::new(folder)).map_err(|e| e.to_string()),
        ["run", address, client, phase, seconds] => run(address, client, phase, seconds, "0"),
        ["run", address, client, phase, seconds, rate] => {
            run(address, client, phase, seconds, rate)
        }
        ["endurance-content", folder] => endurance::write_content(Path::new(folder)),
        ["endurance-settings"] => {
            println!("{}", endurance::settings());
            Ok(())
        }
        ["endurance", address, metrics, folder, seconds, injection] => {
            endurance::run(address, metrics, Path::new(folder), seconds, injection)
        }
        _ => Err("argumentos inválidos; veja o início de generator.rs".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ERRO: {error}");
            ExitCode::FAILURE
        }
    }
}

// --- Conteúdo ------------------------------------------------------------------

const TOOLS: usize = 30;
const PROMPTS: usize = 20;
/// Argumentos diferentes nas chamadas de tool.
const ECHOES: usize = 10;

/// Arquivos do mesmo tamanho em `resources/`.
struct Group {
    prefix: &'static str,
    extension: &'static str,
    size: usize,
    files: usize,
    weight: u32,
}

/// Documentos curtos são os mais lidos, e os grandes, os mais raros. O arquivo
/// binário volta em Base64. São 100, uma página de `resources/list`, e com o
/// resto da pasta ocupam 15,2 dos 16 MB do cache: tudo cabe, com pouca folga.
const RESOURCES: [Group; 5] = [
    Group {
        prefix: "nota",
        extension: "md",
        size: 2 << 10,
        files: 30,
        weight: 26,
    },
    Group {
        prefix: "guia",
        extension: "md",
        size: 16 << 10,
        files: 16,
        weight: 12,
    },
    Group {
        prefix: "imagem",
        extension: "png",
        size: 24 << 10,
        files: 8,
        weight: 4,
    },
    Group {
        prefix: "manual",
        extension: "md",
        size: 64 << 10,
        files: 16,
        weight: 6,
    },
    Group {
        prefix: "catalogo",
        extension: "json",
        size: 384 << 10,
        files: 30,
        weight: 2,
    },
];

impl Group {
    fn name(&self, index: usize) -> String {
        format!("{}-{index:02}", self.prefix)
    }

    fn is_text(&self) -> bool {
        self.extension != "png"
    }

    fn write(&self, root: &Path) -> std::io::Result<()> {
        for index in 0..self.files {
            let file = format!("resources/{}.{}", self.name(index), self.extension);
            fs::write(root.join(file), self.content(index))?;
        }
        Ok(())
    }

    /// Uma leitura de cada arquivo.
    fn requests(&self) -> Category {
        let requests = (0..self.files).map(|index| {
            let name = self.name(index);
            let uri = format!("wlm://resources/{name}.{}", self.extension);
            let mut markers = vec![format!("\"{uri}\"")];
            if self.is_text() {
                markers.push(format!("# Início de {name}"));
                markers.push(format!("Fim de {name}."));
            } else {
                // Os primeiros bytes de um PNG, em Base64.
                markers.push("\"blob\":\"iVBORw0KGg".into());
            }
            Request::new(
                "resources/read",
                Some(uri.clone()),
                format!("\"uri\":\"{uri}\""),
                markers,
            )
        });
        Category {
            weight: self.weight,
            requests: requests.collect(),
        }
    }

    /// Texto com acentos, aspas e quebras de linha, que o JSON precisa escapar.
    fn content(&self, index: usize) -> Vec<u8> {
        let name = self.name(index);
        if !self.is_text() {
            let mut random = Random::new(index as u64);
            // O byte inicial do PNG não é UTF-8.
            let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
            bytes.extend((bytes.len()..self.size).map(|_| random.next() as u8));
            return bytes;
        }
        let mut text = format!("# Início de {name}\n\n");
        let end = format!("\nFim de {name}.\n");
        let mut line = 1;
        while text.len() + end.len() < self.size {
            text +=
                &format!("{line}. A opção \"{name}\" não muda a configuração padrão do serviço.\n");
            line += 1;
        }
        (text + &end).into_bytes()
    }
}

fn write_content(root: &Path) -> std::io::Result<()> {
    for folder in ["tools", "prompts", "resources"] {
        fs::create_dir_all(root.join(folder))?;
    }
    let instructions = "Use as notas para dúvidas rápidas e os manuais para o passo a passo.\n";
    fs::write(root.join("INSTRUCTIONS.md"), instructions.repeat(8))?;
    for index in 0..TOOLS {
        let tool = format!(
            "description: Devolve o texto recebido, no formato {index:02}\n\
             command: [\"echo\", \"formato {index:02}:\", \"{{{{text}}}}\"]\n\
             params:\n  \
               text:\n    \
                 type: string\n    \
                 description: Texto a devolver\n    \
                 required: true\n  \
               lang:\n    \
                 type: string\n    \
                 description: Idioma da resposta\n"
        );
        fs::write(root.join(format!("tools/eco-{index:02}.yaml")), tool)?;
    }
    for index in 0..PROMPTS {
        let prompt = format!(
            "---\ndescription: Revisa um texto, no estilo {index:02}\narguments:\n  \
             - name: texto\n    description: Texto a revisar\n    required: true\n---\n\
             {}Texto: {{{{texto}}}}\nFim do estilo {index:02}.\n",
            "Corrija a gramática e mantenha a \"voz\" de quem escreveu.\n".repeat(15)
        );
        fs::write(root.join(format!("prompts/estilo-{index:02}.md")), prompt)?;
    }
    RESOURCES.iter().try_for_each(|group| group.write(root))
}

// --- Requisições -----------------------------------------------------------------

/// Uma requisição possível e a resposta que ela deve ter.
struct Request {
    method: &'static str,
    /// O que vai no cabeçalho `Mcp-Name`.
    name: Option<String>,
    /// Campos de `params`, sem as chaves.
    params: String,
    /// O que a resposta precisa conter.
    markers: Vec<String>,
    /// A resposta conferida, antes e depois do `id`.
    expected: OnceLock<(Vec<u8>, Vec<u8>)>,
}

impl Request {
    fn new(
        method: &'static str,
        name: Option<String>,
        params: String,
        markers: Vec<String>,
    ) -> Self {
        Self {
            method,
            name,
            params,
            markers,
            expected: OnceLock::new(),
        }
    }

    /// Confere a primeira resposta e a guarda para comparar com as demais.
    fn learn(&self, id: u64, body: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(body);
        let wrong = |what: &str| Err(format!("{}: {what}: {:.300}", self.label(), text));
        if !text.contains("\"result\":") || text.contains("\"isError\":true") {
            return wrong("a resposta não é um resultado");
        }
        if let Some(marker) = self.markers.iter().find(|marker| !text.contains(*marker)) {
            return wrong(&format!("falta {marker:?} na resposta"));
        }
        let Some((before, after)) = split_id(id, body) else {
            return wrong("a resposta é de outra requisição");
        };
        let _ = self.expected.set((before.to_vec(), after.to_vec()));
        Ok(())
    }

    fn check(&self, id: u64, body: &[u8]) -> Result<()> {
        let Some((before, after)) = self.expected.get() else {
            return self.learn(id, body);
        };
        match split_id(id, body) {
            Some(parts) if parts == (before, after) => Ok(()),
            _ => {
                let text = String::from_utf8_lossy(body);
                Err(format!(
                    "{}: resposta diferente da esperada: {text:.300}",
                    self.label()
                ))
            }
        }
    }

    fn label(&self) -> String {
        format!(
            "{} {}",
            self.method,
            self.name.as_deref().unwrap_or_default()
        )
    }
}

/// O que vem antes e depois de `"id":<id>`.
fn split_id(id: u64, body: &[u8]) -> Option<(&[u8], &[u8])> {
    let id = format!("\"id\":{id}");
    let start = find(body, id.as_bytes())?;
    Some((&body[..start], &body[start + id.len()..]))
}

/// Requisições do mesmo tipo e o peso delas no sorteio.
struct Category {
    weight: u32,
    requests: Vec<Request>,
}

/// Em cada 100 requisições, 50 leem resources, 20 pedem prompts e 30 são listas.
fn content_mix() -> Vec<Category> {
    let list = |method, weight, markers: [String; 2]| Category {
        weight,
        requests: vec![Request::new(method, None, String::new(), markers.into())],
    };
    let last = &RESOURCES[0];
    let mut mix = vec![
        list(
            "tools/list",
            12,
            ["\"eco-00\"".into(), format!("\"eco-{:02}\"", TOOLS - 1)],
        ),
        list(
            "prompts/list",
            8,
            [
                "\"estilo-00\"".into(),
                format!("\"estilo-{:02}\"", PROMPTS - 1),
            ],
        ),
        list(
            "resources/list",
            10,
            [
                "/catalogo-00.json\"".into(),
                format!("/{}.md\"", last.name(last.files - 1)),
            ],
        ),
    ];
    let prompts = (0..PROMPTS).map(|index| {
        let name = format!("estilo-{index:02}");
        let params =
            format!(r#""name":"{name}","arguments":{{"texto":"Um texto \"curto\" {index}"}}"#);
        let markers = vec![
            format!(r#"Texto: Um texto \"curto\" {index}\n"#),
            format!("Fim do estilo {index:02}."),
        ];
        Request::new("prompts/get", Some(name), params, markers)
    });
    mix.push(Category {
        weight: 20,
        requests: prompts.collect(),
    });
    mix.extend(RESOURCES.iter().map(Group::requests));
    mix
}

fn tools_mix() -> Vec<Category> {
    let requests = (0..ECHOES).map(|index| {
        let name = format!("eco-{index:02}");
        let params = format!(r#""name":"{name}","arguments":{{"text":"olá {index}"}}"#);
        let markers = vec![format!("formato {index:02}: olá {index}")];
        Request::new("tools/call", Some(name), params, markers)
    });
    vec![Category {
        weight: 1,
        requests: requests.collect(),
    }]
}

fn pick<'a>(mix: &'a [Category], random: &mut Random) -> &'a Request {
    let total: u32 = mix.iter().map(|category| category.weight).sum();
    let mut point = random.below(total);
    for category in mix {
        if point < category.weight {
            let index = random.below(category.requests.len() as u32);
            return &category.requests[index as usize];
        }
        point -= category.weight;
    }
    unreachable!("o sorteio é menor que a soma dos pesos")
}

/// Sorteio com semente (SplitMix64): cada rodada faz as mesmas requisições.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn below(&mut self, limit: u32) -> u32 {
        (((self.next() >> 32) * u64::from(limit)) >> 32) as u32
    }
}

// --- HTTP ------------------------------------------------------------------------

/// Conexão HTTP/1.1 reaproveitada entre requisições.
struct Connection {
    stream: TcpStream,
    buffer: Vec<u8>,
    start: usize,
    end: usize,
    /// Bytes que faltam do pedaço atual, em um canal de eventos.
    chunk: usize,
    /// Texto do canal ainda sem evento completo.
    pending: Vec<u8>,
}

struct Head {
    status: u16,
    length: Option<usize>,
    chunked: bool,
    event_stream: bool,
    session: Option<String>,
}

impl Connection {
    fn open(address: SocketAddr) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&address, TIMEOUT);
        let stream = stream.map_err(|e| format!("falha ao conectar: {e}"))?;
        let options = [
            stream.set_nodelay(true),
            stream.set_read_timeout(Some(TIMEOUT)),
            stream.set_write_timeout(Some(TIMEOUT)),
        ];
        for option in options {
            option.map_err(|e| e.to_string())?;
        }
        Ok(Self {
            stream,
            buffer: vec![0; 32 * 1024],
            start: 0,
            end: 0,
            chunk: 0,
            pending: Vec::new(),
        })
    }

    fn send(&mut self, request: &[u8]) -> Result<()> {
        self.stream
            .write_all(request)
            .map_err(|e| format!("falha no envio: {e}"))
    }

    /// Lê mais bytes do socket. Só é chamada com o buffer vazio.
    fn fill(&mut self) -> Result<()> {
        self.start = 0;
        self.end = match self.stream.read(&mut self.buffer) {
            Ok(0) => return Err("o servidor fechou a conexão".into()),
            Ok(read) => read,
            Err(e) => return Err(format!("falha na leitura: {e}")),
        };
        Ok(())
    }

    fn line(&mut self) -> Result<String> {
        let mut line = Vec::new();
        loop {
            if self.start == self.end {
                self.fill()?;
            }
            let ready = &self.buffer[self.start..self.end];
            if let Some(size) = ready.iter().position(|byte| *byte == b'\n') {
                line.extend_from_slice(&ready[..size]);
                self.start += size + 1;
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return String::from_utf8(line).map_err(|e| e.to_string());
            }
            line.extend_from_slice(ready);
            self.start = self.end;
        }
    }

    /// Passa até `limit` bytes para `target`.
    fn take(&mut self, limit: usize, target: &mut Vec<u8>) -> Result<usize> {
        if self.start == self.end {
            self.fill()?;
        }
        let size = limit.min(self.end - self.start);
        target.extend_from_slice(&self.buffer[self.start..self.start + size]);
        self.start += size;
        Ok(size)
    }

    fn head(&mut self) -> Result<Head> {
        let status = self.line()?;
        let mut head = Head {
            status: status
                .split(' ')
                .nth(1)
                .and_then(|code| code.parse().ok())
                .unwrap_or(0),
            length: None,
            chunked: false,
            event_stream: false,
            session: None,
        };
        loop {
            let line = self.line()?;
            let Some((name, value)) = line.split_once(':') else {
                return Ok(head);
            };
            let value = value.trim();
            match name.to_ascii_lowercase().as_str() {
                "content-length" => head.length = value.parse().ok(),
                "transfer-encoding" => head.chunked = value.eq_ignore_ascii_case("chunked"),
                "content-type" => head.event_stream = value.starts_with("text/event-stream"),
                "mcp-session-id" => head.session = Some(value.to_owned()),
                _ => {}
            }
        }
    }

    fn chunk_size(&mut self) -> Result<usize> {
        let line = self.line()?;
        let size = line.split(';').next().unwrap_or_default().trim();
        usize::from_str_radix(size, 16).map_err(|_| format!("tamanho de pedaço inválido: {line:?}"))
    }

    /// Lê a resposta até o fim. O corpo fica em `body`.
    fn response(&mut self, body: &mut Vec<u8>) -> Result<Head> {
        let head = self.head()?;
        body.clear();
        if head.chunked {
            loop {
                let mut left = self.chunk_size()?;
                let is_last = left == 0;
                while left > 0 {
                    left -= self.take(left, body)?;
                }
                self.line()?;
                if is_last {
                    break;
                }
            }
        } else {
            let mut left = match head.length {
                Some(length) => length,
                None if head.status == 204 => 0,
                None => return Err(format!("resposta {} sem tamanho", head.status)),
            };
            while left > 0 {
                left -= self.take(left, body)?;
            }
        }
        Ok(head)
    }

    /// Lê os cabeçalhos de um canal de eventos.
    fn open_events(&mut self) -> Result<()> {
        let head = self.head()?;
        if head.status != 200 || !head.event_stream || !head.chunked {
            return Err(format!(
                "resposta {} no lugar do canal de eventos",
                head.status
            ));
        }
        Ok(())
    }

    /// Dados do próximo evento, em `data`. Comentários são ignorados.
    fn event(&mut self, data: &mut Vec<u8>) -> Result<()> {
        let mut searched = 0;
        loop {
            let from = usize::saturating_sub(searched, 1);
            if let Some(end) = find(&self.pending[from..], b"\n\n") {
                let end = from + end;
                data.clear();
                for line in self.pending[..end].split(|byte| *byte == b'\n') {
                    if let Some(value) = line.strip_prefix(b"data:") {
                        data.extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                    }
                }
                self.pending.drain(..end + 2);
                searched = 0;
                if data.is_empty() {
                    continue;
                }
                return Ok(());
            }
            searched = self.pending.len();
            if self.chunk == 0 {
                self.chunk = self.chunk_size()?;
                if self.chunk == 0 {
                    return Err("o servidor encerrou o canal de eventos".into());
                }
            }
            let mut pending = std::mem::take(&mut self.pending);
            let taken = self.take(self.chunk, &mut pending);
            self.pending = pending;
            self.chunk -= taken?;
            if self.chunk == 0 {
                self.line()?;
            }
        }
    }

    /// Se o servidor ainda não fechou a conexão, sem esperar.
    fn is_open(&self) -> bool {
        let _ = self.stream.set_nonblocking(true);
        let open = match self.stream.peek(&mut [0]) {
            Ok(read) => read > 0,
            Err(error) => error.kind() == std::io::ErrorKind::WouldBlock,
        };
        let _ = self.stream.set_nonblocking(false);
        open
    }
}

fn find(text: &[u8], part: &[u8]) -> Option<usize> {
    let first = *part.first()?;
    let mut from = 0;
    while let Some(offset) = text[from..].iter().position(|byte| *byte == first) {
        from += offset;
        if text[from..].starts_with(part) {
            return Some(from);
        }
        from += 1;
    }
    None
}

// --- Clientes ----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Stateless,
    Session,
    HttpSse,
}

impl Kind {
    const fn version(self) -> &'static str {
        match self {
            Self::Stateless => "2026-07-28",
            Self::Session => "2025-11-25",
            Self::HttpSse => "2024-11-05",
        }
    }
}

struct Client {
    kind: Kind,
    posts: Connection,
    /// Canal de avisos ou, no HTTP+SSE, a conexão das respostas.
    events: Option<Connection>,
    path: String,
    /// Cabeçalhos iguais em todas as requisições.
    headers: String,
    next_id: u64,
    body: Vec<u8>,
}

impl Client {
    fn connect(kind: Kind, address: SocketAddr, number: usize) -> Result<Self> {
        // Um IP por cliente, como atrás de um proxy reverso. A faixa é a
        // reservada para testes de desempenho (RFC 2544).
        let headers = format!(
            "Host: white-label-mcp:8080\r\nX-Forwarded-For: 198.18.{}.{}\r\n",
            number / 250,
            number % 250 + 1
        );
        let mut client = Self {
            kind,
            posts: Connection::open(address)?,
            events: None,
            path: "/mcp".into(),
            headers,
            // Sempre com a mesma quantidade de dígitos.
            next_id: 100_000_000,
            body: Vec::new(),
        };
        match kind {
            Kind::Stateless => {
                client.headers += "MCP-Protocol-Version: 2026-07-28\r\n";
            }
            Kind::Session => {
                client.initialize()?;
                client.events = Some(client.open_events(address, "/mcp")?);
            }
            Kind::HttpSse => {
                let mut events = client.open_events(address, "/sse")?;
                events.event(&mut client.body)?;
                client.path = String::from_utf8_lossy(&client.body).into_owned();
                client.events = Some(events);
                client.initialize()?;
            }
        }
        Ok(client)
    }

    fn open_events(&self, address: SocketAddr, path: &str) -> Result<Connection> {
        let mut events = Connection::open(address)?;
        let headers = &self.headers;
        events.send(
            format!("GET {path} HTTP/1.1\r\n{headers}Accept: text/event-stream\r\n\r\n").as_bytes(),
        )?;
        events.open_events()?;
        Ok(events)
    }

    fn initialize(&mut self) -> Result<()> {
        let version = self.kind.version();
        let params = format!(
            r#""protocolVersion":"{version}","capabilities":{{}},"clientInfo":{{"name":"wlm-load","version":"1.0.0"}}"#
        );
        let markers = vec![
            format!("\"protocolVersion\":\"{version}\""),
            "\"instructions\":\"Use as notas".into(),
        ];
        let session = self.call(&Request::new("initialize", None, params, markers))?;
        if self.kind == Kind::Session {
            let session = session.ok_or("initialize sem Mcp-Session-Id")?;
            self.headers +=
                &format!("Mcp-Session-Id: {session}\r\nMCP-Protocol-Version: {version}\r\n");
        }
        self.post(
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "",
        )?;
        self.expect(202)?;
        Ok(())
    }

    fn post(&mut self, body: &str, headers: &str) -> Result<()> {
        let request = format!(
            "POST {} HTTP/1.1\r\n{}{headers}Content-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            self.path,
            self.headers,
            body.len()
        );
        self.posts.send(request.as_bytes())
    }

    fn expect(&mut self, status: u16) -> Result<Head> {
        let head = self.posts.response(&mut self.body)?;
        if head.status != status {
            let body = String::from_utf8_lossy(&self.body);
            return Err(format!(
                "resposta {} no lugar de {status}: {body:.300}",
                head.status
            ));
        }
        Ok(head)
    }

    /// Envia a requisição e confere a resposta. Devolve o `Mcp-Session-Id`.
    fn call(&mut self, request: &Request) -> Result<Option<String>> {
        let id = self.send(request.method, request.name.as_deref(), &request.params)?;
        let head = self
            .receive(200)
            .map_err(|e| format!("{}: {e}", request.label()))?;
        request.check(id, &self.body)?;
        Ok(head.session)
    }

    /// Envia uma requisição e devolve o `id` dela.
    fn send(&mut self, method: &str, name: Option<&str>, params: &str) -> Result<u64> {
        let id = self.next_id;
        self.next_id += 1;
        let mut headers = String::new();
        let mut meta = String::new();
        if self.kind == Kind::Stateless {
            headers = format!("Mcp-Method: {method}\r\n");
            if let Some(name) = name {
                headers += &format!("Mcp-Name: {name}\r\n");
            }
            let comma = if params.is_empty() { "" } else { "," };
            meta = format!(
                r#"{comma}"_meta":{{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{{"name":"wlm-load","version":"1.0.0"}},"io.modelcontextprotocol/clientCapabilities":{{}}}}"#
            );
        }
        self.post(
            &format!(
                r#"{{"jsonrpc":"2.0","id":{id},"method":"{method}","params":{{{params}{meta}}}}}"#
            ),
            &headers,
        )?;
        Ok(id)
    }

    /// Lê a resposta para `body`, com o código HTTP esperado. No HTTP+SSE ela vem
    /// pelo canal, e o POST responde sempre 202.
    fn receive(&mut self, status: u16) -> Result<Head> {
        if self.kind != Kind::HttpSse {
            return self.expect(status);
        }
        let head = self.expect(202)?;
        let events = self.events.as_mut().ok_or("cliente sem canal")?;
        loop {
            events.event(&mut self.body)?;
            // Um aviso não tem `id`.
            if !self.body.starts_with(br#"{"jsonrpc":"2.0","method":"#) {
                return Ok(head);
            }
        }
    }

    fn close(mut self) -> Result<()> {
        if self.events.as_ref().is_some_and(|events| !events.is_open()) {
            return Err("o servidor fechou o canal de avisos".into());
        }
        if self.kind == Kind::Session {
            let headers = &self.headers;
            self.posts
                .send(format!("DELETE /mcp HTTP/1.1\r\n{headers}\r\n").as_bytes())?;
            self.expect(204)?;
        }
        Ok(())
    }
}

// --- Medição -----------------------------------------------------------------------

/// Horas de envio de cada cliente: uma por período, em um ponto sorteado dele. A
/// soma dos clientes tem a taxa pedida, com as rajadas do uso real.
#[derive(Clone, Copy)]
struct Schedule {
    period: Duration,
    requests: usize,
}

#[derive(Clone, Copy)]
enum Pace {
    Fixed(Schedule),
    /// Uma requisição atrás da outra, até o fim do tempo.
    Max(Duration),
}

/// O que um cliente mediu. Tempos em microssegundos.
#[derive(Default)]
struct Sample {
    /// Da hora prevista até a resposta. Na fase `max`, igual a `service`.
    latency: Vec<u64>,
    /// Do envio até a resposta.
    service: Vec<u64>,
    /// Atraso do próprio gerador: da hora em que o cliente podia enviar até o
    /// envio.
    lag: Vec<u64>,
    completed: usize,
    /// Previstas, mas não enviadas até o prazo.
    unsent: usize,
    errors: Vec<String>,
    /// Hora da última resposta, contada do início.
    last: Duration,
}

fn micros(time: Duration) -> u64 {
    time.as_micros().try_into().unwrap_or(u64::MAX)
}

/// Dorme em passos cada vez menores. Em máquina virtual, uma espera longa termina
/// até 5 ms atrasada, e o atraso contaria como latência do servidor.
fn sleep_until(time: Instant) {
    loop {
        let left = time.saturating_duration_since(Instant::now());
        if left < Duration::from_micros(100) {
            return thread::sleep(left);
        }
        thread::sleep(left / 2);
    }
}

fn measure(
    client: &mut Client,
    mix: &[Category],
    pace: Pace,
    random: &mut Random,
    start: Instant,
    sample: &mut Sample,
) {
    let mut free = start;
    let mut round = 0;
    loop {
        let planned = match pace {
            Pace::Max(time) => {
                if free >= start + time {
                    return;
                }
                free
            }
            Pace::Fixed(Schedule { period, requests }) => {
                if round == requests {
                    return;
                }
                let place = f64::from(random.below(u32::MAX)) / f64::from(u32::MAX);
                let planned = start + period.mul_f64(round as f64 + place);
                if free > start + period.mul_f64(requests as f64) + TIMEOUT {
                    sample.unsent += 1;
                    sample.latency.push(micros(free - planned));
                    round += 1;
                    continue;
                }
                planned
            }
        };
        round += 1;
        let request = pick(mix, random);
        let ready = planned.max(free);
        sleep_until(ready);
        let sent = Instant::now();
        if let Err(error) = client.call(request) {
            // Um erro já reprova. O cliente para, em vez de repetir a falha.
            sample.errors.push(error);
            return;
        }
        free = Instant::now();
        sample.completed += 1;
        sample.latency.push(micros(free - planned));
        sample.service.push(micros(free - sent));
        sample.lag.push(micros(sent - ready));
        sample.last = free - start;
    }
}

fn run(address: &str, client: &str, phase: &str, seconds: &str, rate: &str) -> Result<()> {
    let kind = match client {
        "stateless" => Kind::Stateless,
        "session" => Kind::Session,
        "http-sse" => Kind::HttpSse,
        _ => return Err(format!("cliente desconhecido: {client}")),
    };
    let time = seconds.parse().map_err(|_| "segundos inválidos")?;
    let time = Duration::from_secs(time);
    let rate: f64 = rate.parse().map_err(|_| "taxa inválida")?;
    let period = CLIENTS as f64 / rate;
    let (pace, mix) = match phase {
        "max" => (Pace::Max(time), content_mix()),
        "fixed" | "tools" if rate > 0.0 => {
            let requests = (time.as_secs_f64() / period).round().max(1.0) as usize;
            let schedule = Schedule {
                period: Duration::from_secs_f64(period),
                requests,
            };
            let mix = if phase == "tools" {
                tools_mix()
            } else {
                content_mix()
            };
            (Pace::Fixed(schedule), mix)
        }
        _ => return Err(format!("fase desconhecida ou sem taxa: {phase}")),
    };
    let address = address
        .to_socket_addrs()
        .map_err(|e| format!("{address}: {e}"))?;
    let address = address.into_iter().next().ok_or("endereço vazio")?;

    // Uma leitura de cada item põe tudo no cache e guarda as respostas certas.
    let mut first = Client::connect(kind, address, CLIENTS)?;
    for request in mix.iter().flat_map(|category| &category.requests) {
        first.call(request)?;
    }
    first.close()?;

    let mix = Arc::new(mix);
    let ready = Arc::new(Barrier::new(CLIENTS + 1));
    let start = Arc::new(OnceLock::new());
    let threads: Vec<_> = (0..CLIENTS)
        .map(|number| {
            let (mix, ready, start) = (mix.clone(), ready.clone(), start.clone());
            let body = move || {
                let mut random = Random::new(number as u64 + 1);
                let mut sample = Sample::default();
                let mut client = Client::connect(kind, address, number);
                if let (Ok(open), false) = (&mut client, phase_is_tools(&mix)) {
                    let warm_up =
                        (0..WARM_UP).try_for_each(|_| open.call(pick(&mix, &mut random)).map(drop));
                    if let Err(error) = warm_up {
                        client = Err(error);
                    }
                }
                // Todos os clientes ficam abertos do início ao fim da medição.
                ready.wait();
                ready.wait();
                if let Ok(open) = &mut client {
                    let start = *start.get().expect("a hora de início já foi escolhida");
                    measure(open, &mix, pace, &mut random, start, &mut sample);
                }
                ready.wait();
                let ended = match client {
                    Ok(client) if sample.errors.is_empty() => client.close(),
                    Ok(_) => Ok(()),
                    Err(error) => Err(error),
                };
                sample.errors.extend(ended.err());
                sample
            };
            thread::Builder::new().stack_size(STACK).spawn(body)
        })
        .collect::<std::io::Result<_>>()
        .map_err(|e| format!("falha ao criar um cliente: {e}"))?;
    ready.wait();
    let cpu = Cpu::read();
    let began = Instant::now() + Duration::from_millis(50);
    let _ = start.set(began);
    ready.wait();
    ready.wait();
    let cpu = Cpu::read().since(cpu, began.elapsed());

    let mut total = Sample::default();
    for thread in threads {
        let sample = thread.join().map_err(|_| "um cliente falhou")?;
        total.latency.extend(sample.latency);
        total.service.extend(sample.service);
        total.lag.extend(sample.lag);
        total.completed += sample.completed;
        total.unsent += sample.unsent;
        total.errors.extend(sample.errors);
        total.last = total.last.max(sample.last);
    }
    // Na taxa fixa, o tempo previsto ou, se o servidor atrasou, o que levou.
    let elapsed = match pace {
        Pace::Fixed(Schedule { period, requests }) => period.mul_f64(requests as f64),
        Pace::Max(time) => time,
    };
    let elapsed = elapsed.max(total.last).as_secs_f64();
    println!(
        "{{\"clients\":{CLIENTS},\"completed\":{},\"unsent\":{},\"errors\":{},\"error_samples\":[{}],\
         \"seconds\":{elapsed:.3},\"requests_per_second\":{:.1},\"latency_ms\":{},\"service_ms\":{},\
         \"generator\":{{\"send_lag_ms\":{},\"cpu_cores\":{:.2},\"throttled_ms\":{:.0}}}}}",
        total.completed,
        total.unsent,
        total.errors.len(),
        samples(&total.errors),
        total.completed as f64 / elapsed,
        percentiles(&mut total.latency),
        percentiles(&mut total.service),
        percentiles(&mut total.lag),
        cpu.cores,
        cpu.throttled_ms,
    );
    Ok(())
}

/// Aquecer tools criaria uma rajada de processos, que não é o que se mede.
fn phase_is_tools(mix: &[Category]) -> bool {
    mix.len() == 1
}

fn percentiles(values: &mut [u64]) -> String {
    values.sort_unstable();
    // O menor valor que cobre pelo menos `percent` da amostra.
    let at = |percent: usize| match values.len() {
        0 => "null".to_owned(),
        size => {
            let micros = values[(size * percent).div_ceil(100).max(1) - 1];
            format!("{:.3}", micros as f64 / 1000.0)
        }
    };
    format!(
        "{{\"p50\":{},\"p95\":{},\"p99\":{},\"max\":{}}}",
        at(50),
        at(95),
        at(99),
        at(100)
    )
}

/// Até cinco erros diferentes, como textos JSON.
fn samples(errors: &[String]) -> String {
    let mut distinct: Vec<&String> = Vec::new();
    for error in errors {
        if distinct.len() < 5 && !distinct.contains(&error) {
            distinct.push(error);
        }
    }
    let quoted = distinct.iter().map(|error| {
        let mut text = String::from("\"");
        for character in error.chars() {
            match character {
                '"' | '\\' => text.extend(['\\', character]),
                character if character.is_control() => text.push(' '),
                character => text.push(character),
            }
        }
        text + "\""
    });
    quoted.collect::<Vec<_>>().join(",")
}

/// CPU usada pelo container do gerador. Perto do limite dele, o número da fase
/// `max` é do gerador, não do servidor.
struct Cpu {
    used: u64,
    throttled: u64,
}

struct CpuUse {
    cores: f64,
    throttled_ms: f64,
}

impl Cpu {
    fn read() -> Self {
        let text = fs::read_to_string("/sys/fs/cgroup/cpu.stat").unwrap_or_default();
        let value = |key: &str| {
            let line = text
                .lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '));
            line.and_then(|value| value.parse().ok()).unwrap_or(0)
        };
        Self {
            used: value("usage_usec"),
            throttled: value("throttled_usec"),
        }
    }

    fn since(self, before: Self, time: Duration) -> CpuUse {
        CpuUse {
            cores: (self.used - before.used) as f64 / time.as_micros() as f64,
            throttled_ms: (self.throttled - before.throttled) as f64 / 1000.0,
        }
    }
}
