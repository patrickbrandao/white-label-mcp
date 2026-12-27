//! Apoio aos testes de integração: sobe o binário real em porta livre, com uma
//! pasta de conteúdo temporária, e garante o encerramento dele.
//!
//! ```ignore
//! let content = Content::new().file("prompts/oi.md", "...");
//! let server = Server::builder(content).env("WLM_MODE", "single").start().await;
//! let response = client().get(server.url("/healthz")).send().await.unwrap();
//! let exit = server.stop().await;
//! ```

// Cada arquivo de tests/ compila este módulo e usa só parte dele.
#![allow(dead_code)]

use std::{
    fs,
    io::{BufRead, BufReader, Read},
    net::SocketAddr,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

pub use rustix::process::{Pid, Signal};
use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::watch;

/// Prazo de cada espera. Só é atingido quando há um defeito.
pub const LIMIT: Duration = Duration::from_secs(15);

/// Pasta de conteúdo de um servidor, apagada no fim do teste.
pub struct Content(TempDir);

impl Content {
    pub fn new() -> Self {
        Self(TempDir::with_prefix("wlm-test-").unwrap())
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
        let target = self.path().join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        // Nomes iniciados por ponto são ignorados pelo servidor.
        let partial = target.with_file_name(".partial");
        fs::write(&partial, bytes).unwrap();
        fs::rename(partial, target).unwrap();
    }

    pub fn remove(&self, path: &str) {
        fs::remove_file(self.path().join(path)).unwrap();
    }

    pub fn path(&self) -> &Path {
        self.0.path()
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

    pub fn pid(&self) -> Pid {
        Pid::from_child(&self.process.child)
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
        let mut lines = self.stdout.clone();
        let wait = lines.wait_for(|lines| lines.iter().any(|line| parse(line)["event"] == name));
        let problem = match tokio::time::timeout(LIMIT, wait).await {
            Ok(Ok(lines)) => {
                let mut events = lines.iter().map(|line| parse(line));
                return events.find(|event| event["event"] == name).unwrap();
            }
            Ok(Err(_)) => "o servidor terminou",
            Err(_) => "o prazo venceu",
        };
        panic!(
            "{problem} sem o evento `{name}`\nlog: {:#?}\nsaída de erro: {:#?}",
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
