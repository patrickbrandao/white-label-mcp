//! Ciclo de vida dos processos: criação, encerramento e recolhimento.
//!
//! Há um só supervisor, porque os filhos são do processo inteiro. Por isso nada
//! mais neste processo pode criar filhos.
//!
//! # Quem recolhe o quê
//! Ninguém espera por "qualquer filho", o que poderia roubar o código de saída
//! de uma tool. O líder de cada tool é recolhido pelo número, por quem cuida
//! dela. Enquanto isso não ocorre, o número dele, que é também o do grupo, não é
//! reaproveitado: um sinal ao grupo nunca atinge outra tool.
//!
//! Órfãos chegam aqui porque o servidor é o PID 1 do container ou, fora dele, um
//! "subreaper". Até ser recolhido, um processo terminado conta no limite de
//! processos do container, que todas as tools dividem. Por isso eles são
//! recolhidos em todo retrato de `/proc`, e o fim de um filho pede um retrato
//! dentro de [`REAP_DELAY`]: ver [`Supervisor::notice_exit`]. Uma varredura, no
//! máximo uma por segundo e só enquanto houver tools, encerra os que sobraram.
//!
//! # De quem é um órfão
//! Todo processo herda a marca da tool que o criou (ver `mark`). Um órfão segue a
//! sorte dela: é encerrado quando ela termina e, até sumir, segura a vaga. Sem
//! marca, não há como saber de quem ele é, e a varredura o encerra.
//!
//! # Encerramento
//! Uma thread própria envia os sinais e conta os prazos. Assim o encerramento não
//! depende do runtime, que pode estar parando.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Display,
    fs, io,
    process::{Child, Command},
    sync::{Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::{Duration, Instant},
};

use rustix::process::{
    Pid, Signal, WaitId, WaitIdOptions, WaitIdStatus, getpid, kill_process, kill_process_group,
    waitid,
};

use super::{
    descriptors,
    family::{Member, Process, processes, relatives},
    mark,
};
use crate::observability::log;

/// Entre `SIGTERM` e `SIGKILL` (006 RF-15).
pub const GRACE: Duration = Duration::from_secs(2);
/// Intervalo entre varreduras.
const SWEEP: Duration = Duration::from_secs(1);
/// Espera entre o fim de um filho e o recolhimento. Reúne os que terminam juntos
/// e dá tempo para o líder de uma tool ser recolhido por quem cuida dela.
const REAP_DELAY: Duration = Duration::from_millis(10);
/// Consultas a um grupo que está sendo encerrado: a primeira e a maior espera.
const FIRST_LOOK: Duration = Duration::from_millis(10);
const LAST_LOOK: Duration = Duration::from_millis(200);
/// Tempo para o sistema concluir um `SIGKILL`, no fim do servidor.
const KILL_MARGIN: Duration = Duration::from_millis(200);
const STACK: usize = 128 * 1024;

pub static SUPERVISOR: Supervisor = Supervisor {
    state: Mutex::new(State {
        next: 0,
        calls: BTreeMap::new(),
        orphans: None,
        sweep_at: None,
        reap_at: None,
        is_sweeping: false,
        is_closing: false,
        is_started: false,
    }),
    changed: Condvar::new(),
    settled: Condvar::new(),
};

pub struct Supervisor {
    state: Mutex<State>,
    /// Há trabalho para a thread.
    changed: Condvar,
    /// Uma tool saiu ou uma varredura terminou.
    settled: Condvar,
}

/// O que acompanha a tool até o último processo dela terminar, como a vaga.
pub type Held = Box<dyn Send>;

struct State {
    next: u64,
    /// Tools em andamento, pela ordem de início.
    calls: BTreeMap<u64, Call>,
    /// Órfãos já vistos. O número é o da primeira tool que não pode tê-los
    /// criado.
    orphans: Option<HashMap<Member, u64>>,
    sweep_at: Option<Instant>,
    /// Um filho terminou, e pode ser um órfão.
    reap_at: Option<Instant>,
    /// Uma varredura começou e ainda não teve efeito.
    is_sweeping: bool,
    is_closing: bool,
    is_started: bool,
}

struct Call {
    leader: Leader,
    held: Held,
    ending: Option<Ending>,
}

/// O primeiro processo da tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Leader {
    /// Está sendo criado.
    Starting,
    Running(Pid),
    /// Terminou e foi recolhido. O número já pode ser de outro processo.
    Reaped(Pid),
}

impl Leader {
    fn pid(self) -> Option<Pid> {
        match self {
            Self::Running(pid) => Some(pid),
            Self::Starting | Self::Reaped(_) => None,
        }
    }
}

struct Ending {
    kill_at: Instant,
    look_at: Instant,
    pause: Duration,
    is_killed: bool,
    /// Processos que saíram do grupo e já receberam `SIGTERM`.
    strays: HashSet<Member>,
}

impl Ending {
    fn new(grace: Duration) -> Self {
        let now = Instant::now();
        Self {
            kill_at: now + grace,
            look_at: now,
            pause: FIRST_LOOK,
            is_killed: false,
            strays: HashSet::new(),
        }
    }
}

/// Como o líder terminou.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Code(i32),
    Signal(i32),
}

/// Uma tool em andamento. Descartar encerra todos os processos dela.
pub struct Running {
    supervisor: &'static Supervisor,
    id: u64,
    leader: Option<Pid>,
}

impl Supervisor {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Registra uma tool antes de criar o processo dela. `None` se o servidor
    /// estiver parando ou se não houver como supervisioná-la.
    pub fn begin(&'static self, held: Held) -> Option<Running> {
        let mut state = self.lock();
        if state.is_closing || !self.start(&mut state) {
            return None;
        }
        let id = state.next;
        state.next += 1;
        let call = Call {
            leader: Leader::Starting,
            held,
            ending: None,
        };
        state.calls.insert(id, call);
        self.schedule_sweep(&mut state, SWEEP);
        Some(Running {
            supervisor: self,
            id,
            leader: None,
        })
    }

    fn start(&'static self, state: &mut State) -> bool {
        if !state.is_started {
            if let Err(error) = descriptors::seal() {
                log::error("tools_unavailable")
                    .field("error", format!("cannot protect open files: {error}"))
                    .emit();
                return false;
            }
            // Sem isto, os órfãos iriam para outro processo. O PID 1 já os
            // recebe.
            #[cfg(target_os = "linux")]
            let _ = rustix::process::set_child_subreaper(Some(getpid()));
            let thread = thread::Builder::new()
                .name("tools".to_owned())
                .stack_size(STACK)
                .spawn(|| self.supervise());
            state.is_started = thread.is_ok();
        }
        state.is_started
    }

    fn schedule_sweep(&self, state: &mut State, delay: Duration) {
        let at = Instant::now() + delay;
        if state.sweep_at.is_none_or(|it| at < it) {
            state.sweep_at = Some(at);
            self.changed.notify_one();
        }
    }

    /// Avisa que algum filho terminou. Quem chama não precisa saber qual.
    pub fn notice_exit(&self) {
        let mut state = self.lock();
        if state.reap_at.is_none() {
            state.reap_at = Some(Instant::now() + REAP_DELAY);
            self.changed.notify_one();
        }
    }

    /// Tira a tool do registro. O que ela segurava deve ser descartado sem a
    /// trava.
    fn remove(&self, state: &mut State, id: u64) -> Option<Held> {
        let call = state.calls.remove(&id)?;
        // No encerramento, quem espera precisa da varredura final logo.
        let delay = if state.is_closing {
            Duration::ZERO
        } else {
            SWEEP
        };
        self.schedule_sweep(state, delay);
        self.settled.notify_all();
        Some(call.held)
    }

    /// Encerra todas as tools e espera que terminem, por até `limit`. Nenhuma
    /// outra começa depois disso. Bloqueia a thread.
    pub fn close(&self, limit: Duration) {
        let deadline = Instant::now() + limit;
        let grace = limit.saturating_sub(KILL_MARGIN).min(GRACE);
        let mut state = self.lock();
        state.is_closing = true;
        for call in state.calls.values_mut() {
            call.end(grace);
        }
        if state.is_started {
            self.schedule_sweep(&mut state, Duration::ZERO);
        }
        self.changed.notify_one();
        while !state.calls.is_empty() || state.sweep_at.is_some() || state.is_sweeping {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            let waited = self.settled.wait_timeout(state, left);
            state = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
    }

    fn supervise(&self) {
        // Processos que já receberam a preferência na falta de memória.
        let mut preferred = HashSet::new();
        loop {
            let (looks, is_sweep) = self.wait_for_work();
            // Quase sempre quem terminou foi um líder, já recolhido.
            if looks.is_empty() && !is_sweep && !has_exited_child() {
                continue;
            }
            let table = processes();
            if is_sweep {
                prefer_children(table.as_deref().unwrap_or_default(), &mut preferred);
            }
            let ended: Vec<_> = looks
                .into_iter()
                .map(|it| it.act(table.as_deref()))
                .collect();

            let mut state = self.lock();
            // Antes de devolver as vagas, para que elas limitem também os
            // processos terminados, e de esquecer os líderes do retrato.
            self.tend(&mut state, table.as_deref().unwrap_or_default(), is_sweep);
            let mut released = Vec::new();
            for (id, seen) in ended {
                match seen {
                    Seen::Gone => released.extend(self.remove(&mut state, id)),
                    Seen::Alive(strays) => {
                        let call = state.calls.get_mut(&id);
                        if let Some(ending) = call.and_then(|it| it.ending.as_mut()) {
                            ending.strays = strays;
                        }
                    }
                }
            }
            if is_sweep {
                state.is_sweeping = false;
                self.settled.notify_all();
            }
            drop(state);
            // Liberar uma vaga pode acordar outra tool.
            drop(released);
        }
    }

    /// Espera até haver o que fazer: os grupos a consultar e se é hora de uma
    /// varredura. Sem nenhum dos dois, é hora de recolher órfãos.
    fn wait_for_work(&self) -> (Vec<Look>, bool) {
        let mut state = self.lock();
        loop {
            let now = Instant::now();
            let mut next = state.sweep_at.into_iter().chain(state.reap_at).min();
            let mut looks = Vec::new();
            for (id, call) in &mut state.calls {
                let Some(ending) = &mut call.ending else {
                    continue;
                };
                // `Running::spawn` a encerra.
                if call.leader == Leader::Starting {
                    continue;
                }
                if ending.look_at <= now {
                    let is_final = ending.kill_at <= now;
                    looks.push(Look {
                        id: *id,
                        leader: call.leader.pid(),
                        is_final,
                        strays: ending.strays.clone(),
                    });
                    if is_final && !ending.is_killed {
                        ending.is_killed = true;
                        ending.pause = FIRST_LOOK;
                    }
                    ending.look_at = now + ending.pause;
                    if !is_final {
                        ending.look_at = ending.look_at.min(ending.kill_at);
                    }
                    ending.pause = (ending.pause * 2).min(LAST_LOOK);
                }
                next = Some(next.map_or(ending.look_at, |it| it.min(ending.look_at)));
            }
            let is_sweep = state.sweep_at.is_some_and(|at| at <= now);
            if is_sweep {
                state.sweep_at = None;
                state.is_sweeping = true;
                // O retrato pode ser anterior ao que estas tools ainda farão.
                if !state.calls.is_empty() {
                    state.sweep_at = Some(now + SWEEP);
                }
            }
            let is_reap = state.reap_at.is_some_and(|at| at <= now);
            if is_reap {
                state.reap_at = None;
            }
            if is_reap || is_sweep || !looks.is_empty() {
                return (looks, is_sweep);
            }
            state = match next {
                Some(at) => {
                    let wait = self.changed.wait_timeout(state, at - now);
                    wait.unwrap_or_else(PoisonError::into_inner).0
                }
                None => (self.changed.wait(state)).unwrap_or_else(PoisonError::into_inner),
            };
        }
    }

    /// Cuida dos filhos diretos que não são líderes de uma tool: recolhe os que
    /// terminaram e, em uma varredura, encerra os que não são de nenhuma.
    fn tend(&self, state: &mut State, table: &[Process], is_sweep: bool) {
        let own = getpid().as_raw_pid();
        // Um líder recolhido depois do retrato ainda aparece nele, e o número
        // pode já ser de outro.
        let leaders: HashSet<Pid> = state
            .calls
            .values()
            .filter_map(|it| match it.leader {
                Leader::Starting => None,
                Leader::Running(pid) | Leader::Reaped(pid) => Some(pid),
            })
            .collect();
        let known = state.orphans.take().unwrap_or_default();
        let mut orphans = HashMap::new();
        let mut doomed = HashSet::new();
        for process in table {
            let member = process.member;
            if process.parent != own || leaders.contains(&member.pid) {
                continue;
            }
            let barrier = known.get(&member).copied().unwrap_or(state.next);
            // Pode ser o líder de uma tool que ainda está sendo criada.
            let mut older = state.calls.range(..barrier);
            let is_settled = older.all(|(_, call)| call.leader != Leader::Starting);
            let owner = process.tool.and_then(|it| state.calls.get(&it));
            if process.is_alive {
                if is_sweep && is_settled && owner.is_none() {
                    doomed.insert(member);
                }
            } else if is_settled || owner.is_some_and(|it| it.leader != Leader::Starting) {
                // Pela marca, é de uma tool cujo líder é outro: não depende das
                // que estão sendo criadas, que com muitas chamadas nunca faltam.
                let _ = reap(member.pid);
                continue;
            }
            orphans.insert(member, barrier);
        }
        for process in relatives(table, None, &doomed) {
            let _ = kill_process(process.member.pid, Signal::KILL);
        }
        if !orphans.is_empty() {
            let delay = if state.is_closing { FIRST_LOOK } else { SWEEP };
            self.schedule_sweep(state, delay);
            state.orphans = Some(orphans);
        }
    }
}

/// Consulta a uma tool que está sendo encerrada.
struct Look {
    id: u64,
    /// Ausente se já foi recolhido.
    leader: Option<Pid>,
    /// O prazo de `SIGTERM` acabou.
    is_final: bool,
    strays: HashSet<Member>,
}

enum Seen {
    /// Nada restou, e o líder foi recolhido.
    Gone,
    Alive(HashSet<Member>),
}

impl Look {
    fn act(self, table: Option<&[Process]>) -> (u64, Seen) {
        if self.is_final
            && let Some(leader) = self.leader
        {
            let _ = kill_process_group(leader, Signal::KILL);
        }
        let has_exited = || self.leader.is_none_or(has_exited);
        let mut strays = self.strays;
        let is_gone = match table {
            // Sem `/proc`, só o fim do prazo garante que o grupo acabou.
            None => self.is_final && has_exited(),
            Some(table) => {
                let mut roots = strays.clone();
                let own = table.iter().filter(|it| it.tool == Some(self.id));
                roots.extend(own.map(|it| it.member));
                let alive = relatives(table, self.leader, &roots);
                for process in &alive {
                    let member = process.member;
                    if self
                        .leader
                        .is_some_and(|it| process.group == it.as_raw_pid())
                    {
                        continue;
                    }
                    if self.is_final {
                        let _ = kill_process(member.pid, Signal::KILL);
                    }
                    if strays.insert(member) && !self.is_final {
                        let _ = kill_process(member.pid, Signal::TERM);
                    }
                }
                // O retrato pode ter perdido um processo recém-criado, mas não
                // o líder, que só termina uma vez.
                alive.is_empty() && has_exited()
            }
        };
        if is_gone {
            self.leader.and_then(finish_group);
            (self.id, Seen::Gone)
        } else {
            (self.id, Seen::Alive(strays))
        }
    }
}

impl Call {
    /// Começa a encerrar a tool. O grupo recebe `SIGTERM` já aqui; os demais
    /// processos, da thread.
    fn end(&mut self, grace: Duration) {
        match &mut self.ending {
            Some(ending) => {
                let kill_at = Instant::now() + grace;
                if kill_at < ending.kill_at {
                    ending.kill_at = kill_at;
                    ending.look_at = ending.look_at.min(kill_at);
                }
            }
            None => {
                self.ending = Some(Ending::new(grace));
                self.terminate();
            }
        }
    }

    fn terminate(&self) {
        if let Some(leader) = self.leader.pid() {
            let _ = kill_process_group(leader, Signal::TERM);
        }
    }
}

impl Running {
    /// Cria o processo, que deve liderar o próprio grupo. Bloqueia a thread até
    /// o programa começar.
    pub fn spawn(&mut self, command: &mut Command) -> io::Result<Child> {
        let child = spawn_alone(self.id, command)?;
        let leader = Pid::from_child(&child);
        self.leader = Some(leader);
        let mut state = self.supervisor.lock();
        if let Some(call) = state.calls.get_mut(&self.id) {
            call.leader = Leader::Running(leader);
            // O servidor começou a parar durante a criação.
            if call.ending.is_some() {
                call.terminate();
                self.supervisor.changed.notify_one();
            }
        }
        Ok(child)
    }

    /// O líder terminou? Ele continua à espera de ser recolhido.
    pub fn has_exited(&self) -> bool {
        self.leader.is_some_and(has_exited)
    }

    /// Recolhe o líder, que já terminou, e encerra o que ele deixou. O que saiu
    /// do grupo é encerrado pela thread, que só então devolve a vaga.
    pub fn finish(self) -> io::Result<Exit> {
        let status = self.leader.and_then(finish_group);
        let mut state = self.supervisor.lock();
        if let Some(call) = state.calls.get_mut(&self.id) {
            call.leader = self.leader.map_or(call.leader, Leader::Reaped);
            call.ending = Some(Ending::new(Duration::ZERO));
            self.supervisor.changed.notify_one();
        }
        drop(state);
        let status = status.ok_or_else(|| io::Error::other("the exit status was lost"))?;
        match (status.exit_status(), status.terminating_signal()) {
            (Some(code), _) => Ok(Exit::Code(code)),
            (None, Some(signal)) => Ok(Exit::Signal(signal)),
            (None, None) => Err(io::Error::other("unknown exit status")),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let mut state = self.supervisor.lock();
        let held = if self.leader.is_none() {
            // Nenhum processo chegou a existir.
            self.supervisor.remove(&mut state, self.id)
        } else {
            // Depois de `finish`, a tool já está sendo encerrada.
            if let Some(call) = state.calls.get_mut(&self.id) {
                call.end(GRACE);
                self.supervisor.changed.notify_one();
            }
            None
        };
        drop(state);
        drop(held);
    }
}

/// Cria o processo, um de cada vez. A marca é do servidor inteiro, e o processo a
/// copia ao nascer. Fora do Linux, há outro motivo: as pontas dos pipes só deixam
/// de ser herdáveis depois de criadas, e uma tool criada nesse instante manteria
/// aberta a saída da outra, que não terminaria.
fn spawn_alone(id: u64, command: &mut Command) -> io::Result<Child> {
    static TURN: Mutex<()> = Mutex::new(());
    let turn = TURN.lock().unwrap_or_else(PoisonError::into_inner);
    mark::put(id);
    let child = command.spawn()?;
    drop(turn);
    #[cfg(target_os = "linux")]
    prefer_for_oom(&child);
    Ok(child)
}

/// Quando falta memória, o sistema encerra primeiro quem tem o maior valor (006
/// RF-22). Os filhos o herdam. Se não der, a tool roda assim mesmo.
#[cfg(target_os = "linux")]
fn prefer_for_oom(child: &Child) {
    prefer(child.id());
}

fn prefer(pid: impl Display) {
    let _ = fs::write(format!("/proc/{pid}/oom_score_adj"), "1000");
}

/// Alcança os filhos que o programa criou antes de [`prefer_for_oom`] e os
/// descendentes deles. `preferred` são os já alcançados, para que cada processo
/// custe uma só escrita.
fn prefer_children(table: &[Process], preferred: &mut HashSet<Member>) {
    let own = getpid().as_raw_pid();
    let children = table.iter().filter(|it| it.parent == own);
    let children = children.map(|it| it.member).collect();
    let alive = relatives(table, None, &children);
    let alive: HashSet<_> = alive.into_iter().map(|it| it.member).collect();
    for member in alive.difference(preferred) {
        prefer(member.pid.as_raw_pid());
    }
    *preferred = alive;
}

fn has_exited(leader: Pid) -> bool {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    !matches!(waitid(WaitId::Pid(leader), options), Ok(None))
}

/// Se há um filho terminado à espera de ser recolhido. Não diz qual.
fn has_exited_child() -> bool {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    matches!(waitid(WaitId::All, options), Ok(Some(_)))
}

/// Encerra o que restar no grupo e só então recolhe o líder.
fn finish_group(leader: Pid) -> Option<WaitIdStatus> {
    let _ = kill_process_group(leader, Signal::KILL);
    reap(leader)
}

fn reap(pid: Pid) -> Option<WaitIdStatus> {
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG;
    waitid(WaitId::Pid(pid), options).ok().flatten()
}
