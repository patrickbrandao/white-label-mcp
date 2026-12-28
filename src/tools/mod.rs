//! Execução de processos. Dono dos processos em andamento.
//!
//! # Uso
//! `main` cria um [`Tools`] com o limitador de `access` e entrega um [`Runner`]
//! a cada requisição:
//!
//! ```ignore
//! let tools = Tools::new(slots);
//! let runners = tools.clone();
//! let app = transport::service(&config, source, move |client| runners.runner(client.ip), ...);
//! // Depois de atender, dentro do prazo final:
//! tools::close(FINAL_GRACE);
//! ```
//!
//! Nada mais no processo do servidor pode criar filhos: ver `supervisor`.
//!
//! # Caminho de uma chamada
//! 1. `arguments` confere os valores e monta os argumentos, sem shell;
//! 2. [`Slots`] dá a vez;
//! 3. `launch` acha o programa, monta o ambiente e cria o processo, em outra
//!    thread;
//! 4. `output` lê a saída até ela acabar, e o resultado sai quando o líder
//!    termina;
//! 5. `supervisor` encerra o que restar. Descartar a future em qualquer ponto
//!    tem o mesmo efeito.

mod arguments;
mod descriptors;
mod family;
mod launch;
mod mark;
mod output;
mod slots;
mod supervisor;
#[cfg(test)]
mod tests;

use std::{
    ffi::OsString,
    io,
    net::IpAddr,
    sync::{
        Arc, Once,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    signal::unix::{SignalKind, signal},
    sync::Semaphore,
    task::spawn_blocking,
    time::{Instant, timeout},
};

pub use output::max_text;
pub use slots::{Busy, Slots};

use self::{
    arguments::Texts,
    launch::{Launch, Launched},
    output::Capture,
    supervisor::{Exit, Running, SUPERVISOR},
};
use crate::{
    content::{
        model::{Action, Command, Environment, Tool},
        source::{LoadFailed, ToolHost},
    },
    observability::log,
    protocol::{ToolCall, ToolFailed, ToolOutput, ToolRunner},
};

/// Argumentos maiores que isto são conferidos em outra thread: um `pattern`
/// sobre 1 MiB ocuparia a de atendimento por muito tempo.
const INLINE_ARGUMENTS: usize = 4 * 1024;
/// Processos em preparo ao mesmo tempo. Cada um ocupa uma thread, e a criação em
/// si é de um por vez.
const SPAWNS: usize = 2;

/// Encerra todas as tools e espera que terminem, por até `limit`: `SIGTERM` na
/// hora e `SIGKILL` pouco antes do fim. Nenhuma outra começa depois disso.
/// Bloqueia a thread; chame depois de atender as requisições.
pub fn close(limit: Duration) {
    SUPERVISOR.close(limit);
}

/// Executor das tools do container. Clonar aponta para o mesmo.
pub struct Tools<S>(Arc<Shared<S>>);

impl<S> Clone for Tools<S> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

struct Shared<S> {
    slots: S,
    spawns: Arc<Semaphore>,
    /// Cria [`watch_exits`], na primeira tool.
    watch: Once,
    counters: Arc<Counters>,
    /// Variáveis do container. Trocada nos testes.
    environment: fn() -> Vec<(OsString, OsString)>,
}

#[derive(Default)]
struct Counters {
    running: AtomicUsize,
    queued: AtomicUsize,
    timeouts: AtomicU64,
    refusals: AtomicU64,
}

/// Situação das tools, para as métricas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Em execução, com as que estão sendo encerradas: as que ocupam vaga.
    pub running: usize,
    /// À espera de vaga.
    pub queued: usize,
    /// Tempos de execução esgotados desde o início.
    pub timeouts: u64,
    /// Chamadas sem vaga desde o início: fila cheia ou espera esgotada.
    pub refusals: u64,
}

impl<S: Slots> Tools<S> {
    pub fn new(slots: S) -> Self {
        Self::with_environment(slots, || std::env::vars_os().collect())
    }

    fn with_environment(slots: S, environment: fn() -> Vec<(OsString, OsString)>) -> Self {
        Self(Arc::new(Shared {
            slots,
            spawns: Arc::new(Semaphore::new(SPAWNS)),
            watch: Once::new(),
            counters: Arc::default(),
            environment,
        }))
    }

    /// Executor das chamadas de um cliente.
    pub fn runner(&self, client: IpAddr) -> Runner<S> {
        Runner {
            tools: self.clone(),
            client,
        }
    }

    pub fn stats(&self) -> Stats {
        let counters = &self.0.counters;
        Stats {
            running: counters.running.load(Ordering::Relaxed),
            queued: counters.queued.load(Ordering::Relaxed),
            timeouts: counters.timeouts.load(Ordering::Relaxed),
            refusals: counters.refusals.load(Ordering::Relaxed),
        }
    }
}

/// Soma um a um contador até ser descartado.
struct Counted(Arc<Counters>, fn(&Counters) -> &AtomicUsize);

impl Counted {
    fn new(counters: &Arc<Counters>, field: fn(&Counters) -> &AtomicUsize) -> Self {
        field(counters).fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(counters), field)
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.1(&self.0).fetch_sub(1, Ordering::Relaxed);
    }
}

/// Executor das chamadas de um cliente.
pub struct Runner<S> {
    tools: Tools<S>,
    client: IpAddr,
}

/// Por que uma execução não chegou ao fim.
enum Failure {
    /// O processo não foi criado.
    Start(io::Error),
    /// O servidor está parando.
    Closing,
    /// Falha do servidor, ainda sem registro no log.
    Internal(io::Error),
    /// Falha do servidor, já registrada.
    Load,
}

impl From<LoadFailed> for Failure {
    fn from(_: LoadFailed) -> Self {
        Self::Load
    }
}

impl<A: ToolHost, S: Slots> ToolRunner<A> for Runner<S> {
    async fn run(&self, server: &A, call: ToolCall<'_>) -> Result<ToolOutput, ToolFailed> {
        let shared = &*self.tools.0;
        let mut record = Record::new(server.label(), call.tool.name());
        let limits = server.limits();
        let limit = call.command.timeout.unwrap_or(limits.tool_timeout);

        let arguments = match prepare(call).await {
            Ok(Ok(arguments)) => arguments,
            Ok(Err(reason)) => {
                record.result = "invalid_arguments";
                return Ok(ToolOutput::error(format!("Invalid arguments: {reason}")));
            }
            Err(error) => return Err(record.fail(&error)),
        };

        record.since = Instant::now();
        let queued = Counted::new(&shared.counters, |it| &it.queued);
        let permit = shared.slots.acquire(self.client, limit).await;
        drop(queued);
        record.start();
        let permit = match permit {
            Ok(permit) => permit,
            Err(busy) => {
                shared.counters.refusals.fetch_add(1, Ordering::Relaxed);
                record.result = match busy {
                    Busy::QueueFull => "queue_full",
                    Busy::TimedOut => "queue_timeout",
                };
                return Ok(ToolOutput::error(busy.to_string()));
            }
        };

        let running = Counted::new(&shared.counters, |it| &it.running);
        // O contador sai antes da vaga: quem a receber já não vê esta tool.
        let held = Box::new((running, permit));
        let mut capture = Capture::new(limits.tool_max_output);
        let work = shared.execute(server, call.command, arguments, held, &mut capture);
        let ended = timeout(limit, work).await;
        record.bytes = capture.total;
        Ok(match ended {
            Ok(Ok(Exit::Code(0))) => {
                record.set_exit("success", 0);
                ToolOutput::success(capture.into_success())
            }
            Ok(Ok(Exit::Code(code))) => {
                record.set_exit("exit_code", code);
                ToolOutput::error(capture.into_failure(&format!("Exit code: {code}")))
            }
            Ok(Ok(Exit::Signal(signal))) => {
                record.set_exit("signal", signal);
                let reason = format!("The command was terminated by signal {signal}.");
                ToolOutput::error(capture.into_failure(&reason))
            }
            Err(_) => {
                shared.counters.timeouts.fetch_add(1, Ordering::Relaxed);
                record.result = "timeout";
                let reason = format!("The command timed out after {limit:?}.");
                ToolOutput::error(capture.into_failure(&reason))
            }
            Ok(Err(Failure::Start(error))) => {
                record.result = "not_started";
                log::warn("tool_not_started")
                    .server(server.label())
                    .field("tool", call.tool.name())
                    .field("error", error.to_string())
                    .emit();
                let reason = launch::explain(&error);
                ToolOutput::error(format!("The command could not be started: {reason}."))
            }
            Ok(Err(Failure::Closing)) => {
                record.result = "not_started";
                ToolOutput::error("The server cannot start commands now.")
            }
            Ok(Err(Failure::Internal(error))) => return Err(record.fail(&error)),
            Ok(Err(Failure::Load)) => {
                record.result = "failed";
                return Err(ToolFailed);
            }
        })
    }
}

/// Confere e monta os argumentos. O primeiro erro é do servidor; o segundo, do
/// agente.
async fn prepare(call: ToolCall<'_>) -> io::Result<Result<Texts, String>> {
    if call.arguments.len() <= INLINE_ARGUMENTS {
        return Ok(arguments::prepare(call.command, call.arguments));
    }
    let tool: Arc<Tool> = Arc::clone(call.tool);
    let arguments = call.arguments.to_owned();
    let work = spawn_blocking(move || match tool.action() {
        Action::Command(command) => arguments::prepare(command, &arguments),
        Action::ListSkills | Action::ReadSkill => Err("not a command".to_owned()),
    });
    work.await.map_err(io::Error::other)
}

impl<S: Slots> Shared<S> {
    /// Cria o processo, lê a saída e espera o fim. Descartar a future encerra
    /// tudo; `held` só é descartado depois do último processo.
    async fn execute<A: ToolHost>(
        &self,
        server: &A,
        command: &Command,
        arguments: Texts,
        held: supervisor::Held,
        capture: &mut Capture,
    ) -> Result<Exit, Failure> {
        // Na vez da tool, e não antes da fila: outro servidor pode ter mudado.
        let environment = match &command.environment {
            Environment::None => launch::environment(&Environment::None, &[], []),
            declared => {
                let secrets = server.secret_variables().await?;
                launch::environment(declared, &secrets, (self.environment)())
            }
        };
        let launch = Launch {
            mount: server.mounted_dir().to_owned(),
            root: server.working_dir().to_owned(),
            program: command.program.clone(),
            arguments,
            environment,
        };
        let spawn = Arc::clone(&self.spawns).acquire_owned().await;
        let spawn = spawn.map_err(|error| Failure::Internal(io::Error::other(error)))?;
        // Só o Linux entrega os órfãos ao servidor.
        if cfg!(target_os = "linux") {
            self.watch.call_once(|| drop(tokio::spawn(watch_exits())));
        }
        let running = SUPERVISOR.begin(held).ok_or(Failure::Closing)?;
        // Se esta future for descartada, o processo criado também é, e com isso
        // encerrado.
        let work = spawn_blocking(move || {
            let launched = launch.start(running);
            drop(spawn);
            launched
        });
        let launched = work.await.map_err(io::Error::other);
        let launched = launched.map_err(Failure::Internal)?;
        let Launched {
            running,
            stdout,
            stderr,
        } = launched.map_err(Failure::Start)?;
        let read = capture.read(stdout, stderr).await;
        read.map_err(Failure::Internal)?;
        wait(&running).await.map_err(Failure::Internal)?;
        running.finish().map_err(Failure::Internal)
    }
}

/// Avisa o supervisor a cada filho terminado. Sem isto, os órfãos só seriam
/// recolhidos no fim de uma tool ou na varredura.
async fn watch_exits() {
    let Ok(mut child) = signal(SignalKind::child()) else {
        return;
    };
    while child.recv().await.is_some() {
        SUPERVISOR.notice_exit();
    }
}

/// Espera o líder terminar. A saída já acabou, e por isso quase nunca há o que
/// esperar.
async fn wait(running: &Running) -> io::Result<()> {
    // Antes da consulta, para que um sinal entre as duas não se perca.
    let mut child = signal(SignalKind::child())?;
    while !running.has_exited() {
        child.recv().await;
    }
    Ok(())
}

/// Evento de uma chamada, registrado no fim ou quando ela é descartada. Nunca
/// traz parâmetros nem saída (010 RF-15).
struct Record<'a> {
    server: &'a str,
    tool: &'a str,
    since: Instant,
    queued: Duration,
    result: &'static str,
    code: Option<i32>,
    bytes: u64,
}

impl<'a> Record<'a> {
    fn new(server: &'a str, tool: &'a str) -> Self {
        Self {
            server,
            tool,
            since: Instant::now(),
            queued: Duration::ZERO,
            result: "cancelled",
            code: None,
            bytes: 0,
        }
    }

    /// Fim da fila.
    fn start(&mut self) {
        self.queued = self.since.elapsed();
        self.since = Instant::now();
    }

    fn set_exit(&mut self, result: &'static str, code: i32) {
        self.result = result;
        self.code = Some(code);
    }

    fn fail(&mut self, error: &io::Error) -> ToolFailed {
        self.result = "failed";
        log::error("tool_failed")
            .server(self.server)
            .field("tool", self.tool)
            .field("error", error.to_string())
            .emit();
        ToolFailed
    }
}

impl Drop for Record<'_> {
    fn drop(&mut self) {
        let milliseconds = |it: Duration| u64::try_from(it.as_millis()).unwrap_or(u64::MAX);
        log::info("tool")
            .server(self.server)
            .field("tool", self.tool)
            .field("result", self.result)
            .field("code", self.code)
            .field("duration_ms", milliseconds(self.since.elapsed()))
            .field("queued_ms", milliseconds(self.queued))
            .field("bytes", self.bytes)
            .emit();
    }
}
