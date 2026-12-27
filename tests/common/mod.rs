//! Apoio aos testes de integração: sobe o binário real em porta livre, com uma
//! pasta de conteúdo temporária, e garante o encerramento dele.
//!
//! ```ignore
//! let content = Content::new().file("prompts/oi.md", "...");
//! let server = Server::builder(content).env("WLM_MODE", "single").start().await;
//! let response = client().get(server.url("/healthz")).send().await.unwrap();
//! let exit = server.stop().await;
//! ```
//!
//! O cliente MCP dos testes está em [`mcp`], o apoio às tools em execução, em
//! [`tools`], e [`mcp_tests!`] declara os testes.

// Cada arquivo de tests/ compila este módulo e usa só parte dele.
#![allow(dead_code)]

pub mod mcp;
pub mod tools;

use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub use rustix::process::{Pid, Signal};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::watch;

/// Prazo de cada espera. Só é atingido quando há um defeito.
pub const LIMIT: Duration = Duration::from_secs(15);

/// Declara os testes de um arquivo a partir de funções comuns, que continuam
/// formatadas e verificadas pelo lint. As de `both_modes` recebem um [`Mode`] e
/// rodam uma vez em cada modo de operação; as de `once` não recebem nada.
///
/// `ignore = "motivo";` na primeira linha deixa todos fora da execução normal.
///
/// ```ignore
/// mcp_tests! {
///     both_modes: [lists_prompts]
///     once: [unknown_folder_is_not_found]
/// }
/// ```
#[macro_export]
macro_rules! mcp_tests {
    (ignore = $reason:literal; $($rest:tt)*) => {
        $crate::mcp_tests! { @ [#[ignore = $reason]] $($rest)* }
    };
    (@ $ignore:tt
        $(both_modes: [$($both:ident),* $(,)?])?
        $(once: [$($once:ident),* $(,)?])?
    ) => {
        $($(mod $both {
            $crate::mcp_tests! { @case $ignore single, super::$both($crate::common::Mode::Single) }
            $crate::mcp_tests! { @case $ignore multi, super::$both($crate::common::Mode::Multi) }
        })*)?
        $($(mod $once {
            $crate::mcp_tests! { @case $ignore once, super::$once() }
        })*)?
    };
    (@case [$($ignore:tt)*] $name:ident, $call:expr) => {
        #[tokio::test]
        $($ignore)*
        async fn $name() {
            $call.await;
        }
    };
    ($($rest:tt)*) => { $crate::mcp_tests! { @ [] $($rest)* } };
}

/// Modo de operação (003 RF-05 e RF-06).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Single,
    Multi,
}

/// Pasta do servidor MCP dos testes, no modo vários.
pub const FOLDER: &str = "demo";

impl Mode {
    /// Prepara um servidor em que `content` é um servidor MCP: a raiz ou, no
    /// modo vários, a pasta [`FOLDER`]. O endereço dele vem de [`Server::mcp`].
    pub fn builder(self, content: Content) -> Builder {
        match self {
            Self::Single => Server::builder(content).env("WLM_MODE", "single"),
            Self::Multi => Server::builder(content.nested(FOLDER)).env("WLM_MODE", "multi"),
        }
    }

    /// [`Self::builder`] com atualização rápida, para os testes de mudança.
    pub fn fast(self, content: Content) -> Builder {
        self.builder(content).env("WLM_REFRESH_INTERVAL", "100ms")
    }
}

/// Pasta de conteúdo de um servidor, apagada no fim do teste.
pub struct Content {
    root: TempDir,
    /// Onde os métodos escrevem: a raiz ou a pasta de um servidor MCP.
    base: PathBuf,
}

impl Content {
    pub fn new() -> Self {
        let root = TempDir::with_prefix("wlm-test-").unwrap();
        let base = root.path().to_owned();
        Self { root, base }
    }

    /// Passa o que já existe para a subpasta `name`, e tudo o que for escrito
    /// daqui em diante.
    fn nested(mut self, name: &str) -> Self {
        let base = self.base.join(name);
        let entries: Vec<_> = fs::read_dir(&self.base).unwrap().collect();
        fs::create_dir(&base).unwrap();
        for entry in entries {
            let entry = entry.unwrap();
            fs::rename(entry.path(), base.join(entry.file_name())).unwrap();
        }
        self.base = base;
        self
    }

    /// Cópia da pasta de exemplo usada na conformidade.
    pub fn example() -> Self {
        let content = Self::new();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/conformance/content");
        copy(&source, content.path());
        content
    }

    /// Acrescenta um arquivo ao montar a pasta.
    pub fn file(self, path: &str, bytes: impl AsRef<[u8]>) -> Self {
        self.write(path, bytes);
        self
    }

    /// Cria ou troca um arquivo e as pastas que faltarem. A troca é atômica: o
    /// servidor em execução nunca lê um arquivo pela metade.
    pub fn write(&self, path: &str, bytes: impl AsRef<[u8]>) {
        let target = self.base.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        // Nomes iniciados por ponto são ignorados pelo servidor.
        let partial = target.with_file_name(".partial");
        fs::write(&partial, bytes).unwrap();
        fs::rename(partial, target).unwrap();
    }

    /// Acrescenta um script que pode ser executado diretamente.
    pub fn script(self, path: &str, text: &str) -> Self {
        let content = self.file(path, text);
        let mode = fs::Permissions::from_mode(0o755);
        fs::set_permissions(content.base.join(path), mode).unwrap();
        content
    }

    /// Acrescenta um link simbólico ao montar a pasta.
    pub fn link(self, path: &str, target: impl AsRef<Path>) -> Self {
        let link = self.base.join(path);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(target, link).unwrap();
        self
    }

    /// Se existe um arquivo, como os que as tools de teste criam.
    pub fn has(&self, path: &str) -> bool {
        self.base.join(path).exists()
    }

    pub fn remove(&self, path: &str) {
        fs::remove_file(self.base.join(path)).unwrap();
    }

    pub fn remove_folder(&self, path: &str) {
        fs::remove_dir_all(self.base.join(path)).unwrap();
    }

    /// Raiz da pasta montada.
    pub fn path(&self) -> &Path {
        self.root.path()
    }
}

/// `fs::copy` preserva a permissão de execução dos scripts.
fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// Cliente HTTP que ignora proxies do ambiente.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(LIMIT)
        .build()
        .unwrap()
}

pub struct Builder {
    command: Command,
    content: Content,
}

impl Builder {
    pub fn env(mut self, name: &str, value: &str) -> Self {
        self.command.env(name, value);
        self
    }

    /// Limita os arquivos que o servidor pode abrir.
    pub fn open_files(mut self, limit: u32) -> Self {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("ulimit -n {limit} && exec \"$0\""))
            .arg(self.command.get_program());
        for (name, value) in self.command.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }
        self.command = command;
        self
    }

    /// Inicia o servidor e espera que ele esteja escutando.
    pub async fn start(self) -> Server {
        let process = self.spawn();
        let event = process.wait_event("listening").await;
        let address = event["address"].as_str().unwrap().parse().unwrap();
        Server { process, address }
    }

    /// Para configurações que devem impedir a inicialização: espera o processo
    /// terminar sozinho.
    pub async fn run_to_exit(self) -> Exit {
        self.spawn().wait_exit().await
    }

    fn spawn(mut self) -> Process {
        let mut child = self
            .command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = capture(child.stdout.take().unwrap());
        let stderr = capture(child.stderr.take().unwrap());
        Process {
            child,
            stdout,
            stderr,
            content: self.content,
        }
    }
}

/// Servidor em execução. Ao sair de escopo, inclusive em um panic, o processo é
/// encerrado e recolhido.
pub struct Server {
    process: Process,
    pub address: SocketAddr,
}

impl Server {
    /// Prepara o binário real com a pasta `content`. As variáveis do servidor
    /// que existirem no ambiente de quem roda os testes não chegam a ele.
    pub fn builder(content: Content) -> Builder {
        let mut command = Command::new(env!("CARGO_BIN_EXE_white-label-mcp"));
        for (name, _) in std::env::vars_os() {
            let text = name.to_string_lossy();
            if text.starts_with("WLM_") || text == "TRUSTED_PROXIES" {
                command.env_remove(&name);
            }
        }
        command
            .env("WLM_ROOT", content.path())
            .env("WLM_LISTEN", "127.0.0.1:0")
            .env("WLM_LOG_LEVEL", "debug");
        Builder { command, content }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.address)
    }

    pub fn content(&self) -> &Content {
        &self.process.content
    }

    /// O servidor MCP de [`Mode::builder`].
    pub fn mcp(&self) -> mcp::Endpoint {
        let content = self.content();
        let folder = content.base.strip_prefix(content.path()).unwrap();
        self.folder(folder.to_str().unwrap())
    }

    /// O servidor MCP de uma pasta, no modo vários; vazio, o do modo único.
    pub fn folder(&self, name: &str) -> mcp::Endpoint {
        let prefix = if name.is_empty() { "" } else { "/" };
        mcp::Endpoint::new(self.url(&format!("{prefix}{name}")))
    }

    pub fn pid(&self) -> Pid {
        Pid::from_child(&self.process.child)
    }

    /// RAM do processo, em KiB. No Linux, por `/proc`: o `ps` do busybox não
    /// aceita as opções dos outros, e há imagens sem nenhum.
    pub fn resident_memory(&self) -> u64 {
        let pid = self.pid().as_raw_nonzero().to_string();
        if cfg!(target_os = "linux") {
            let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
            let line = status.lines().find_map(|it| it.strip_prefix("VmRSS:"));
            let size = line.and_then(|it| it.trim().strip_suffix(" kB"));
            return size.unwrap_or_else(|| panic!("{status}")).parse().unwrap();
        }
        let result = Command::new("ps").args(["-o", "rss=", "-p", &pid]).output();
        let text = String::from_utf8(result.unwrap().stdout).unwrap();
        text.trim().parse().unwrap()
    }

    /// Envia bytes crus e devolve o início da resposta, até o fim dos
    /// cabeçalhos, em minúsculas. Não envia o que faltar da requisição.
    pub fn raw(&self, request: &str) -> String {
        let mut stream = TcpStream::connect_timeout(&self.address, LIMIT).unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        // O servidor pode responder e fechar antes de receber tudo.
        let _ = stream.write_all(request.as_bytes());
        let mut head = Vec::new();
        let mut byte = [0];
        while !head.ends_with(b"\r\n\r\n") {
            match stream.read(&mut byte) {
                Ok(1) => head.push(byte[0]),
                end => panic!("resposta incompleta ({end:?}): {head:?}"),
            }
        }
        String::from_utf8(head).unwrap().to_ascii_lowercase()
    }

    pub fn signal(&self, signal: Signal) {
        rustix::process::kill_process(self.pid(), signal).unwrap();
    }

    /// Eventos registrados até agora.
    pub fn logs(&self) -> Vec<Value> {
        self.process.logs()
    }

    /// Espera o primeiro evento `name`, já registrado ou futuro.
    pub async fn wait_event(&self, name: &str) -> Value {
        self.process.wait_event(name).await
    }

    /// Espera um evento que atenda à condição, já registrado ou futuro.
    pub async fn wait_log(&self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        self.process.wait_log(what, matches).await
    }

    /// Envia `SIGTERM` e espera o fim do processo.
    pub async fn stop(self) -> Exit {
        self.signal(Signal::TERM);
        self.wait_exit().await
    }

    /// Espera o processo terminar por outro motivo.
    pub async fn wait_exit(self) -> Exit {
        self.process.wait_exit().await
    }
}

/// Endereço das métricas de um servidor (010 RF-18).
pub struct Metrics {
    url: String,
}

impl Metrics {
    /// O servidor precisa de `WLM_METRICS_LISTEN`.
    pub async fn new(server: &Server) -> Self {
        let event = server.wait_event("metrics_listening").await;
        let address = event["address"].as_str().unwrap();
        let url = format!("http://{address}/metrics");
        Self { url }
    }

    /// Valores atuais das séries, com os rótulos como aparecem na página. Todos
    /// vêm da mesma leitura.
    pub async fn read<const N: usize>(&self, series: [&str; N]) -> [u64; N] {
        let reply = client().get(&self.url).send().await.unwrap();
        let text = reply.text().await.unwrap();
        series.map(|name| {
            let value = text
                .lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '));
            let value = value.unwrap_or_else(|| panic!("sem `{name}`: {text}"));
            value.parse().unwrap()
        })
    }
}

/// O que restou de um processo terminado.
#[derive(Debug)]
pub struct Exit {
    pub status: ExitStatus,
    /// Todos os eventos do log.
    pub logs: Vec<Value>,
    /// Saída de erro, que o servidor só usa fora do funcionamento normal.
    pub stderr: String,
}

impl Exit {
    /// O primeiro evento `name`.
    pub fn event(&self, name: &str) -> &Value {
        self.logs
            .iter()
            .find(|event| event["event"] == name)
            .unwrap_or_else(|| panic!("evento `{name}` ausente: {self:#?}"))
    }
}

type Lines = watch::Receiver<Vec<String>>;

struct Process {
    child: Child,
    stdout: Lines,
    stderr: Lines,
    content: Content,
}

impl Process {
    fn logs(&self) -> Vec<Value> {
        self.stdout.borrow().iter().map(|l| parse(l)).collect()
    }

    async fn wait_event(&self, name: &str) -> Value {
        self.wait_log(name, |event| event["event"] == name).await
    }

    async fn wait_log(&self, what: &str, matches: impl Fn(&Value) -> bool) -> Value {
        let mut lines = self.stdout.clone();
        let wait = lines.wait_for(|lines| lines.iter().any(|line| matches(&parse(line))));
        let problem = match tokio::time::timeout(LIMIT, wait).await {
            Ok(Ok(lines)) => {
                let mut events = lines.iter().map(|line| parse(line));
                return events.find(|event| matches(event)).unwrap();
            }
            Ok(Err(_)) => "o servidor terminou",
            Err(_) => "o prazo venceu",
        };
        panic!(
            "{problem} sem o evento `{what}`\nlog: {:#?}\nsaída de erro: {:#?}",
            *self.stdout.borrow(),
            *self.stderr.borrow()
        );
    }

    async fn wait_exit(mut self) -> Exit {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(
                started.elapsed() < LIMIT,
                "o servidor não terminou; log: {:#?}",
                *self.stdout.borrow()
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        // As últimas linhas podem chegar depois do fim do processo.
        for lines in [&mut self.stdout, &mut self.stderr] {
            let closed = tokio::time::timeout(LIMIT, lines.wait_for(|_| false)).await;
            assert!(closed.is_ok(), "a saída do servidor continuou aberta");
        }
        Exit {
            status,
            logs: self.logs(),
            stderr: self.stderr.borrow().join("\n"),
        }
    }
}

/// Roda antes de a pasta de conteúdo ser apagada.
impl Drop for Process {
    fn drop(&mut self) {
        // Sem efeito quando o processo já terminou.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Toda linha da saída padrão é um evento em JSON.
fn parse(line: &str) -> Value {
    serde_json::from_str(line).unwrap_or_else(|error| panic!("log inválido ({error}): {line}"))
}

/// Lê a saída em uma thread, para o servidor nunca parar com o pipe cheio. O
/// canal se fecha quando a saída termina.
fn capture(output: impl Read + Send + 'static) -> Lines {
    let (sender, receiver) = watch::channel(Vec::new());
    std::thread::spawn(move || {
        for line in BufReader::new(output).split(b'\n') {
            let Ok(line) = line else { break };
            let line = String::from_utf8_lossy(&line).into_owned();
            sender.send_modify(|lines| lines.push(line));
        }
    });
    receiver
}

/// Se ainda existe um processo com este identificador, mesmo que terminado e
/// não recolhido.
pub fn process_exists(pid: Pid) -> bool {
    rustix::process::test_kill_process(pid).is_ok()
}

/// Repete `probe` até ele devolver um valor.
pub async fn eventually<T>(what: &str, mut probe: impl AsyncFnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        assert!(started.elapsed() < LIMIT, "o prazo venceu: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
