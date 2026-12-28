//! Tools simultâneas por cliente e no container, com fila (006 RF-17 e RF-18).
//!
//! Um cliente é um IPv4 ou um bloco IPv6 `/64`, o menor que um provedor entrega:
//! contado por endereço, o limite não valeria para quem tem um bloco inteiro.
//!
//! A vez é da chamada mais antiga cujo cliente esteja abaixo do limite dele. Um
//! cliente no limite não atrasa os outros.

use std::{
    collections::{HashMap, VecDeque, hash_map::Entry},
    net::{IpAddr, Ipv6Addr},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::{sync::oneshot, time::timeout};

/// Chamadas em espera no container.
const QUEUE_MAX: usize = 100;
/// Lugares da fila que qualquer chamada pode ocupar. Os demais são só para
/// clientes sem outra chamada em espera: um deles sozinho não nega a fila aos
/// outros.
const QUEUE_SHARED: usize = QUEUE_MAX / 2;

/// Vagas para executar tools. Clonar é barato e aponta para as mesmas vagas.
#[derive(Clone)]
pub struct ToolSlots(Arc<Shared>);

struct Shared {
    per_client: usize,
    total: usize,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    running: usize,
    /// Tools em execução de cada cliente. Sem nenhuma, ele sai daqui.
    clients: HashMap<IpAddr, usize>,
    /// Por ordem de chegada. Nunca há aqui uma chamada que já poderia executar.
    queue: VecDeque<Waiter>,
    next_ticket: u64,
}

struct Waiter {
    ticket: u64,
    client: IpAddr,
    wake: oneshot::Sender<()>,
}

/// Por que uma chamada não executou.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    /// Não há lugar na fila. A recusa é imediata.
    QueueFull,
    /// A espera venceu.
    TimedOut,
}

/// Uso do momento, para as métricas.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SlotStats {
    pub running: usize,
    pub queued: usize,
}

/// Vaga ocupada, até ser descartada.
#[must_use = "descartar libera a vaga"]
pub struct Permit {
    shared: Arc<Shared>,
    client: IpAddr,
    /// Presente enquanto a chamada não sabe se já saiu da fila.
    ticket: Option<u64>,
}

impl ToolSlots {
    pub fn new(per_client: usize, total: usize) -> Self {
        Self(Arc::new(Shared {
            per_client,
            total,
            state: Mutex::default(),
        }))
    }

    /// Ocupa uma vaga, esperando até `wait` na fila. `ip` é o do cliente, já
    /// resolvido. Descartar a espera devolve o lugar.
    pub async fn acquire(&self, ip: IpAddr, wait: Duration) -> Result<Permit, Busy> {
        let client = client_of(ip);
        let permit = |ticket| Permit {
            shared: Arc::clone(&self.0),
            client,
            ticket,
        };
        let (mut permit, woken) = {
            let mut state = self.0.lock();
            if self.0.has_room(&state, client) {
                state.start(client);
                return Ok(permit(None));
            }
            if !state.may_wait(client) {
                return Err(Busy::QueueFull);
            }
            let ticket = state.next_ticket;
            state.next_ticket += 1;
            let (wake, woken) = oneshot::channel();
            state.queue.push_back(Waiter {
                ticket,
                client,
                wake,
            });
            (permit(Some(ticket)), woken)
        };
        match timeout(wait, woken).await {
            Ok(Ok(())) => {
                permit.ticket = None;
                Ok(permit)
            }
            _ => Err(Busy::TimedOut),
        }
    }

    pub fn stats(&self) -> SlotStats {
        let state = self.0.lock();
        SlotStats {
            running: state.running,
            queued: state.queue.len(),
        }
    }
}

impl Shared {
    /// As seções protegidas não deixam estado pela metade em um panic.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_room(&self, state: &State, client: IpAddr) -> bool {
        let running = state.clients.get(&client).copied().unwrap_or_default();
        state.running < self.total && running < self.per_client
    }

    /// Desocupa uma vaga e a passa adiante. Só uma chamada pode aproveitá-la: as
    /// que já esperavam não podiam executar sem ela.
    fn release(&self, state: &mut State, client: IpAddr) {
        state.stop(client);
        let next = state
            .queue
            .iter()
            .position(|waiter| self.has_room(state, waiter.client));
        if let Some(waiter) = next.and_then(|next| state.queue.remove(next)) {
            state.start(waiter.client);
            // Quem desistiu ainda vai descartar o `Permit`, que devolve a vaga.
            let _ = waiter.wake.send(());
        }
    }
}

impl State {
    fn start(&mut self, client: IpAddr) {
        self.running += 1;
        *self.clients.entry(client).or_default() += 1;
    }

    fn stop(&mut self, client: IpAddr) {
        self.running -= 1;
        if let Entry::Occupied(mut running) = self.clients.entry(client) {
            *running.get_mut() -= 1;
            if *running.get() == 0 {
                running.remove();
            }
        }
    }

    fn may_wait(&self, client: IpAddr) -> bool {
        let is_waiting = || self.queue.iter().any(|waiter| waiter.client == client);
        let queued = self.queue.len();
        queued < QUEUE_SHARED || (queued < QUEUE_MAX && !is_waiting())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        let place = self.ticket.and_then(|ticket| {
            let mut queue = state.queue.iter();
            queue.position(|waiter| waiter.ticket == ticket)
        });
        match place {
            Some(place) => drop(state.queue.remove(place)),
            // Também quem desistiu logo depois de receber a vaga.
            None => self.shared.release(&mut state, self.client),
        }
    }
}

/// Endereço que representa o cliente nos contadores e nas sessões.
pub(crate) fn client_of(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(ip) => Ipv6Addr::from_bits(ip.to_bits() & !u128::from(u64::MAX)).into(),
        ip => ip,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        task::{Context, Poll, Waker},
    };

    use tokio::time::{Instant, advance};

    use super::*;

    const WAIT: Duration = Duration::from_secs(30);

    type Waiting = Pin<Box<dyn Future<Output = Result<Permit, Busy>>>>;

    /// Cliente IPv4 de número `client`.
    fn ip(client: u8) -> IpAddr {
        [45, 80, 10, client].into()
    }

    /// Chega uma chamada, que tenta uma vez.
    fn call(slots: &ToolSlots, ip: IpAddr) -> (Waiting, Poll<Result<Permit, Busy>>) {
        let slots = slots.clone();
        let mut waiting: Waiting = Box::pin(async move { slots.acquire(ip, WAIT).await });
        let result = poll(&mut waiting);
        (waiting, result)
    }

    fn poll(waiting: &mut Waiting) -> Poll<Result<Permit, Busy>> {
        waiting
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
    }

    fn run(slots: &ToolSlots, ip: IpAddr) -> Permit {
        match call(slots, ip).1 {
            Poll::Ready(Ok(permit)) => permit,
            _ => panic!("{ip} deveria executar"),
        }
    }

    fn wait(slots: &ToolSlots, ip: IpAddr) -> Waiting {
        let (waiting, result) = call(slots, ip);
        assert!(result.is_pending(), "{ip} deveria esperar");
        waiting
    }

    fn assert_refused(slots: &ToolSlots, ip: IpAddr) {
        let result = call(slots, ip).1;
        assert!(matches!(result, Poll::Ready(Err(Busy::QueueFull))));
    }

    fn granted(waiting: &mut Waiting) -> Option<Permit> {
        match poll(waiting) {
            Poll::Ready(result) => result.ok(),
            Poll::Pending => None,
        }
    }

    fn assert_stats(slots: &ToolSlots, running: usize, queued: usize) {
        assert_eq!(slots.stats(), SlotStats { running, queued });
    }

    fn assert_empty(slots: &ToolSlots) {
        assert_stats(slots, 0, 0);
        assert!(slots.0.lock().clients.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn call_31_of_a_client_waits_and_another_client_runs() {
        let slots = ToolSlots::new(30, 100);
        let mut held = Vec::from_iter((0..30).map(|_| run(&slots, ip(1))));
        let mut waiting = wait(&slots, ip(1));
        let other = run(&slots, ip(2));
        assert_stats(&slots, 31, 1);

        // A vaga de outro cliente não serve.
        drop(other);
        assert!(granted(&mut waiting).is_none());
        held.pop();
        let permit = granted(&mut waiting).unwrap();
        assert_stats(&slots, 30, 0);
        drop((held, permit, waiting));
        assert_empty(&slots);
    }

    #[tokio::test(start_paused = true)]
    async fn the_container_limit_holds_for_every_client() {
        let slots = ToolSlots::new(30, 100);
        let mut held = Vec::from_iter((0..100).map(|call| run(&slots, ip(call / 30))));
        let mut waiting = wait(&slots, ip(9));
        held.pop();
        assert!(granted(&mut waiting).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn arrival_order_skips_only_clients_at_their_limit() {
        let slots = ToolSlots::new(2, 3);
        let first = run(&slots, ip(1));
        let _second = run(&slots, ip(1));
        let third = run(&slots, ip(2));
        let mut waiting = [1, 1, 2, 3].map(|client| wait(&slots, ip(client)));

        // O cliente 1 está no limite: passa a chamada mais antiga dos outros.
        drop(third);
        let of_2 = granted(&mut waiting[2]).unwrap();
        assert!(waiting.iter_mut().skip(3).all(|it| granted(it).is_none()));
        // Dentro do cliente, e entre clientes com vaga, vale a chegada.
        drop(first);
        let of_1 = granted(&mut waiting[0]).unwrap();
        drop(of_2);
        assert!(granted(&mut waiting[1]).is_none());
        let of_3 = granted(&mut waiting[3]).unwrap();
        drop(of_1);
        assert!(granted(&mut waiting[1]).is_some());
        drop(of_3);
    }

    #[tokio::test(start_paused = true)]
    async fn one_client_cannot_fill_the_queue() {
        let slots = ToolSlots::new(1, 1);
        let running = run(&slots, ip(0));
        let mut waiting = Vec::from_iter((0..QUEUE_SHARED).map(|_| wait(&slots, ip(0))));
        assert_refused(&slots, ip(0));
        // Os lugares reservados: um por cliente.
        for client in 1..=50 {
            waiting.push(wait(&slots, ip(client)));
            assert_refused(&slots, ip(client));
        }
        assert_stats(&slots, 1, QUEUE_MAX);
        assert_refused(&slots, ip(99));
        // A recusa não ocupa nem libera nada.
        assert_stats(&slots, 1, QUEUE_MAX);

        drop(waiting.pop());
        waiting.push(wait(&slots, ip(99)));
        drop(waiting);
        drop(running);
        assert_empty(&slots);
    }

    #[tokio::test(start_paused = true)]
    async fn waiting_ends_at_the_given_time() {
        let slots = ToolSlots::new(1, 1);
        let running = run(&slots, ip(1));
        let started = Instant::now();
        let result = slots.acquire(ip(1), WAIT).await;
        assert_eq!(result.err(), Some(Busy::TimedOut));
        assert_eq!(started.elapsed(), WAIT);
        assert_stats(&slots, 1, 0);
        let result = slots.acquire(ip(1), Duration::ZERO).await;
        assert_eq!(result.err(), Some(Busy::TimedOut));

        let (result, ()) = tokio::join!(slots.acquire(ip(1), WAIT), async {
            advance(WAIT / 2).await;
            drop(running);
        });
        assert_eq!(started.elapsed(), WAIT + WAIT / 2);
        drop(result.ok().unwrap());
        assert_empty(&slots);
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_call_passes_its_turn() {
        let slots = ToolSlots::new(1, 1);
        let running = run(&slots, ip(1));
        let [first, second, mut third] = [1, 1, 1].map(|client| wait(&slots, ip(client)));
        // Antes de ter a vaga.
        drop(first);
        assert_stats(&slots, 1, 2);
        // Depois de recebê-la, sem ter chegado a saber.
        drop(running);
        assert_stats(&slots, 1, 1);
        drop(second);
        assert_stats(&slots, 1, 0);
        drop(granted(&mut third).unwrap());
        assert_empty(&slots);
    }

    #[test]
    fn an_ipv6_client_is_its_whole_block() {
        let client = |text: &str| client_of(text.parse().unwrap());
        assert_eq!(client("2804:1:2:3::1"), client("2804:1:2:3:ffff::9"));
        assert_ne!(client("2804:1:2:3::1"), client("2804:1:2:4::1"));
        assert_ne!(client("45.80.10.1"), client("45.80.10.2"));
        assert_eq!(client("::ffff:45.80.10.1"), client("45.80.10.1"));
    }

    /// Chegadas, términos, desistências e esperas vencidas ao acaso, comparados
    /// com as regras depois de cada passo.
    #[tokio::test(start_paused = true)]
    async fn random_use_keeps_the_rules() {
        const PER_CLIENT: usize = 3;
        const TOTAL: usize = 8;
        let mut seed = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            usize::try_from(seed >> 33).unwrap() % below
        };
        let slots = ToolSlots::new(PER_CLIENT, TOTAL);
        let mut running: Vec<(IpAddr, Permit)> = Vec::new();
        let mut waiting: Vec<(IpAddr, Waiting)> = Vec::new();
        let (mut refused, mut expired) = (0, 0);
        for step in 0..50_000 {
            // Alterna períodos de fila cheia e de fila vazia.
            let arrivals = if step / 1000 % 2 == 0 { 7 } else { 3 };
            match random(10) {
                action if action < arrivals => {
                    // Metade das chamadas é de um só cliente.
                    let client = if random(2) == 0 { 0 } else { random(120) };
                    let client = ip(u8::try_from(client).unwrap());
                    match call(&slots, client) {
                        (_, Poll::Ready(Ok(permit))) => running.push((client, permit)),
                        (_, Poll::Ready(Err(_))) => refused += 1,
                        (call, Poll::Pending) => waiting.push((client, call)),
                    }
                }
                7 if !waiting.is_empty() => {
                    drop(waiting.remove(random(waiting.len())));
                }
                8 => advance(WAIT / 50).await,
                _ if !running.is_empty() => {
                    drop(running.swap_remove(random(running.len())));
                }
                _ => {}
            }
            // Nem toda vaga recebida é percebida na hora.
            if random(3) > 0 {
                let mut still = Vec::new();
                for (client, mut call) in waiting {
                    match poll(&mut call) {
                        Poll::Ready(Ok(permit)) => running.push((client, permit)),
                        Poll::Ready(Err(busy)) => {
                            assert_eq!(busy, Busy::TimedOut);
                            expired += 1;
                        }
                        Poll::Pending => still.push((client, call)),
                    }
                }
                waiting = still;
                assert_stats(&slots, running.len(), waiting.len());
            }

            let state = slots.0.lock();
            assert_eq!(
                state.running + state.queue.len(),
                running.len() + waiting.len()
            );
            assert!(state.running <= TOTAL && state.queue.len() <= QUEUE_MAX);
            assert_eq!(state.running, state.clients.values().sum::<usize>());
            assert!(
                state
                    .clients
                    .values()
                    .all(|count| (1..=PER_CLIENT).contains(count))
            );
            // Ninguém espera podendo executar, e a ordem é a de chegada.
            assert!(
                !state
                    .queue
                    .iter()
                    .any(|waiter| slots.0.has_room(&state, waiter.client))
            );
            assert!(state.queue.iter().is_sorted_by_key(|waiter| waiter.ticket));
        }
        assert!(refused > 0 && expired > 0, "{refused} {expired}");
        drop((running, waiting));
        assert_empty(&slots);
    }

    /// Com várias threads, toda chamada acorda e termina.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_wake_up_is_lost() {
        let slots = ToolSlots::new(2, 3);
        let mut calls = tokio::task::JoinSet::new();
        for client in 0..60 {
            let slots = slots.clone();
            calls.spawn(async move {
                for round in 0..200_u32 {
                    if (client + round) % 5 == 0 {
                        // Desiste durante a espera.
                        let call = slots.acquire(ip(200), WAIT);
                        let _ = timeout(Duration::from_micros(50), call).await;
                    }
                    let client = ip(u8::try_from(client).unwrap());
                    let permit = slots.acquire(client, WAIT).await.ok().unwrap();
                    tokio::task::yield_now().await;
                    drop(permit);
                }
            });
        }
        let all = timeout(WAIT / 2, calls.join_all()).await;
        assert!(all.is_ok(), "{:?}", slots.stats());
        assert_empty(&slots);
    }
}
