//! Apoio aos testes de tools: scripts em `sh`, que rodam no macOS, no Linux e no
//! busybox, e a procura dos processos que eles deixam.
//!
//! Os scripts trocam sinais com o teste por arquivos iniciados por ponto na
//! pasta do servidor MCP, que o servidor ignora.

use std::{
    fs,
    path::Path,
    process::Command,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use serde_json::{Value, json};
use tokio::{
    task::JoinHandle,
    time::{Instant, sleep},
};

use super::{
    Content, Pid, Server, Signal, eventually,
    mcp::{Client, Reply, Request},
};

/// Prazo entre pedir o fim de uma tool e ela sumir: os 2 s entre `SIGTERM` e
/// `SIGKILL` (006 RF-15), com folga para uma máquina ocupada.
pub const KILL_LIMIT: Duration = Duration::from_secs(5);

/// Pasta com a tool `sh`, que executa o texto de `script`.
pub fn content() -> Content {
    Content::new().file("tools/sh.json", shell().to_string())
}

/// Declaração da tool `sh`.
pub fn shell() -> Value {
    json!({
        "description": "Runs a script",
        "command": ["sh", "-c", "{{script}}"],
        "params": {"script": {"type": "string", "required": true}},
    })
}

/// `params` de `tools/call` para a tool `sh`.
pub fn script(text: &str) -> Value {
    json!({"name": "sh", "arguments": {"script": text}})
}

/// Texto do resultado de uma tool e se ele indica falha.
pub fn output(result: &Value) -> (&str, bool) {
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 1, "{result}");
    assert_eq!(content[0]["type"], "text", "{result}");
    let is_error = match result.get("isError") {
        None => false,
        Some(value) => value.as_bool().unwrap(),
    };
    (content[0]["text"].as_str().unwrap(), is_error)
}

/// Chama uma tool que deve terminar bem e devolve a saída dela.
pub async fn succeed(client: &mut Client, name: &str, arguments: Value) -> String {
    let result = client.call_tool(name, arguments).await;
    let result = result.unwrap_or_else(|error| panic!("{name}: {error}"));
    let (text, is_error) = output(&result);
    assert!(!is_error, "{name}: {text}");
    text.to_owned()
}

/// Chama uma tool que deve falhar com um resultado que o agente possa ler.
pub async fn fail(client: &mut Client, name: &str, arguments: Value) -> String {
    let result = client.call_tool(name, arguments).await;
    let result = result.unwrap_or_else(|error| panic!("{name}: {error}"));
    let (text, is_error) = output(&result);
    assert!(is_error, "{name}: {text:?}");
    assert!(!text.is_empty(), "{name}: falha sem explicação");
    text.to_owned()
}

/// Onde as specs não dizem de que tipo é o erro: resultado com `isError` ou erro
/// do protocolo.
pub async fn refuse(client: &mut Client, name: &str, arguments: Value) -> String {
    match client.call_tool(name, arguments).await {
        Err(error) => error.to_string(),
        Ok(result) => {
            let (text, is_error) = output(&result);
            assert!(is_error, "{name}: {text:?}");
            text.to_owned()
        }
    }
}

/// Envia sem esperar a resposta. `abort` na tarefa derruba a conexão.
pub fn send(request: Request) -> JoinHandle<Reply> {
    tokio::spawn(request.send())
}

/// Derruba a conexão de uma chamada em andamento.
pub async fn hang_up(call: JoinHandle<Reply>) {
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
}

/// Número único que identifica os processos de um teste. Serve de argumento para
/// `sleep`: são dias, muito além de qualquer prazo. O que restar é encerrado ao
/// sair de escopo.
pub struct Mark(String);

impl Mark {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        Self(format!("{}{index:03}", std::process::id()))
    }

    /// Processos vivos com o número entre os argumentos.
    pub fn processes(&self) -> Vec<Pid> {
        let mut list = processes();
        list.retain(|it| it.arguments.split_whitespace().any(|word| word == self.0));
        list.iter()
            .map(|it| Pid::from_raw(it.pid).unwrap())
            .collect()
    }

    /// Espera haver ao menos `count` processos.
    pub async fn appear(&self, count: usize) {
        eventually("a tool não começou", async || {
            (self.processes().len() >= count).then_some(())
        })
        .await;
    }

    /// Espera não haver mais nenhum processo.
    pub async fn vanish(&self, limit: Duration) {
        let started = Instant::now();
        while !self.processes().is_empty() {
            assert!(started.elapsed() < limit, "a tool continua em execução");
            sleep(Duration::from_millis(20)).await;
        }
    }
}

impl std::fmt::Display for Mark {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Drop for Mark {
    fn drop(&mut self) {
        for pid in self.processes() {
            let _ = rustix::process::kill_process(pid, Signal::KILL);
        }
    }
}

struct Process {
    pid: i32,
    parent: i32,
    /// Separados por espaços; vazio para o que espera ser recolhido.
    arguments: String,
}

/// Todos os processos da máquina. No Linux, por `/proc`: o `ps` do busybox não
/// aceita as opções dos outros, e há imagens sem nenhum.
fn processes() -> Vec<Process> {
    if cfg!(target_os = "linux") {
        let entries = fs::read_dir("/proc").unwrap();
        // Um processo pode sumir durante a leitura.
        return entries
            .filter_map(|entry| listed(&entry.ok()?.path()))
            .collect();
    }
    let mut command = Command::new("ps");
    let result = command
        .args(["-A", "-ww", "-o", "pid=,ppid=,args="])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    let text = String::from_utf8_lossy(&result.stdout);
    let mut list = Vec::new();
    for line in text.lines() {
        let (pid, rest) = line.trim_start().split_once(' ').unwrap();
        let (parent, arguments) = rest.trim_start().split_once(' ').unwrap();
        list.push(Process {
            pid: pid.parse().unwrap(),
            parent: parent.parse().unwrap(),
            arguments: arguments.to_owned(),
        });
    }
    list
}

/// O processo de uma pasta de `/proc`.
fn listed(path: &Path) -> Option<Process> {
    let pid = path.file_name()?.to_str()?.parse().ok()?;
    // `pid (nome) estado pai ...`, e o nome pode ter parênteses.
    let stat = fs::read(path.join("stat")).ok()?;
    let stat = String::from_utf8_lossy(&stat);
    let parent = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?;
    let arguments = fs::read(path.join("cmdline")).ok()?;
    Some(Process {
        pid,
        parent: parent.parse().ok()?,
        arguments: String::from_utf8_lossy(&arguments).replace('\0', " "),
    })
}

/// Espera o servidor não ter nenhum processo filho, nem terminado à espera de ser
/// recolhido.
pub async fn no_children(server: &Server) {
    let parent = server.pid().as_raw_pid();
    eventually("restou um processo filho", async || {
        (!processes().iter().any(|it| it.parent == parent)).then_some(())
    })
    .await;
}

/// Script que só termina quando o teste mandar.
pub struct Hold<'a> {
    server: &'a Server,
    mark: Mark,
}

impl<'a> Hold<'a> {
    pub fn new(server: &'a Server) -> Self {
        let mark = Mark::new();
        Self { server, mark }
    }

    /// `params` da chamada identificada por `id`, que termina com esse texto.
    pub fn params(&self, id: &str) -> Value {
        self.params_with(id, ":")
    }

    /// O mesmo, com um comando a mais antes do fim.
    pub fn params_with(&self, id: &str, last: &str) -> Value {
        let wait = format!("until [ -e .go.{id} ]; do sleep 0.05; done");
        let mark = &self.mark;
        script(&format!(
            ": > .started.{id}; {wait}; {last}; echo {id} # {mark}"
        ))
    }

    pub fn has_started(&self, id: &str) -> bool {
        self.server.content().has(&format!(".started.{id}"))
    }

    pub async fn started(&self, id: &str) {
        eventually(&format!("{id} não começou"), async || {
            self.has_started(id).then_some(())
        })
        .await;
    }

    /// Dá tempo de a chamada chegar e confere que ela não começou.
    pub async fn assert_waiting(&self, id: &str) {
        sleep(Duration::from_millis(300)).await;
        assert!(!self.has_started(id), "{id} não esperou");
    }

    /// Deixa a chamada terminar.
    pub fn release(&self, id: &str) {
        self.server.content().write(&format!(".go.{id}"), "");
    }

    /// Deixa a chamada terminar e confere a resposta.
    pub async fn finish(&self, id: &str, call: JoinHandle<Reply>) {
        self.release(id);
        assert_eq!(
            output(&call.await.unwrap().result()),
            (&*format!("{id}\n"), false)
        );
    }
}
