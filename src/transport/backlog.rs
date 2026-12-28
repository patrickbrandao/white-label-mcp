//! Teto de bytes do que espera o cliente de uma conexão HTTP+SSE ler (004
//! RF-29).
//!
//! Requisições e respostas têm tetos separados: requisições na fila nunca impedem
//! que saia a resposta que as liberaria. No processo, metade do espaço das
//! respostas é só para conexões sem outra resposta à espera ou em envio: um
//! cliente parado ocupa no máximo um lugar dela, por mais tools que chame.

use std::{sync::Arc, time::Duration};

use tokio::{
    sync::{Mutex, MutexGuard, OwnedSemaphorePermit, Semaphore},
    time::timeout,
};

/// Teto das requisições de uma conexão: cabe o maior corpo aceito.
const REQUESTS_MAX: usize = super::body::BODY_MAX;
/// Teto das respostas de uma conexão: cabem oito com a saída padrão das tools.
const ANSWERS_MAX: usize = 1536 * 1024;
/// O mesmo para o processo. Somados, os dois tetos dão 8 MiB.
const PROCESS_MAX: usize = 4 * 1024 * 1024;
/// O que uma requisição ou uma resposta na fila ocupa além dos próprios bytes.
const OVERHEAD: usize = 2 * 1024;
/// Unidade em que os tetos são contados.
const UNIT: usize = 1024;
/// Quanto uma tool espera por espaço ocupado por outras conexões. Uma escrita sem
/// progresso fecha a conexão em 30 s (001 RF-03); o espaço dela chega a tempo.
const PATIENCE: Duration = Duration::from_secs(35);

/// Tetos do processo.
pub(super) struct ProcessBacklog {
    requests: Arc<Semaphore>,
    answers: Arc<Semaphore>,
    /// Para a única resposta de uma conexão.
    first_answers: Arc<Semaphore>,
}

/// Tetos de uma conexão.
pub(super) struct Backlog {
    requests: Arc<Semaphore>,
    answers: Arc<Semaphore>,
    /// Quem espera por espaço no processo, um de cada vez: na fila de lá, cada
    /// conexão ocupa uma só posição.
    turn: Mutex<()>,
    /// Ocupado enquanto uma resposta é preparada, na vez dela, e enviada.
    delivery: Mutex<()>,
}

/// Espaço ocupado em uma conexão e no processo.
pub(super) struct Space {
    connection: OwnedSemaphorePermit,
    process: OwnedSemaphorePermit,
}

impl Default for ProcessBacklog {
    fn default() -> Self {
        Self {
            requests: semaphore(PROCESS_MAX),
            answers: semaphore(PROCESS_MAX / 2),
            first_answers: semaphore(PROCESS_MAX / 2),
        }
    }
}

impl Default for Backlog {
    fn default() -> Self {
        Self {
            requests: semaphore(REQUESTS_MAX),
            answers: semaphore(ANSWERS_MAX),
            turn: Mutex::default(),
            delivery: Mutex::default(),
        }
    }
}

impl ProcessBacklog {
    /// Espaço livre para requisições e para respostas.
    #[cfg(test)]
    pub fn free(&self) -> [usize; 2] {
        let units = |it: &Semaphore| it.available_permits();
        let answers = units(&self.answers) + units(&self.first_answers);
        [units(&self.requests) * UNIT, answers * UNIT]
    }
}

impl Backlog {
    /// Ocupa o espaço de uma requisição, pelo tamanho do corpo, sem esperar.
    pub fn request(&self, process: &ProcessBacklog, body: usize) -> Option<Space> {
        // O maior corpo aceito sempre cabe em uma conexão sem outro pendente.
        let units = units((body + OVERHEAD).min(REQUESTS_MAX));
        Some(Space {
            connection: try_acquire(&self.requests, units)?,
            process: try_acquire(&process.requests, units)?,
        })
    }

    /// Marca o preparo e o envio de uma resposta na vez dela, até o valor
    /// devolvido ser descartado.
    pub async fn deliver(&self) -> MutexGuard<'_, ()> {
        self.delivery.lock().await
    }

    /// Ocupa o espaço de uma resposta com até `max` bytes. Espera sem prazo pelo
    /// cliente desta conexão e, pelos outros, até [`PATIENCE`]; `None` depois
    /// disso. Uma que não caiba na conexão a ocupa inteira.
    pub async fn answer(&self, process: &ProcessBacklog, max: usize) -> Option<Space> {
        let units = answer_units(max);
        let _turn = self.turn.lock().await;
        let connection = acquire(&self.answers, units).await?;
        let alone = async {
            drop(self.delivery.lock().await);
            // Só há tanto espaço quando não há outra resposta nesta conexão.
            let rest = ANSWERS_MAX / UNIT - connection.num_permits();
            drop(acquire(&self.answers, u32::try_from(rest).ok()?).await?);
            acquire(&process.first_answers, units).await
        };
        let found = async {
            tokio::select! {
                biased;
                permit = acquire(&process.answers, units) => permit,
                permit = alone => permit,
            }
        };
        let process = timeout(PATIENCE, found).await.ok()??;
        Some(Space {
            connection,
            process,
        })
    }
}

impl Space {
    /// Há espaço para uma resposta de `bytes`, ou para tudo o que cabe em uma conexão?
    pub fn covers(&self, bytes: usize) -> bool {
        let units = answer_units(bytes) as usize;
        [&self.connection, &self.process].map(|it| it.num_permits() >= units) == [true; 2]
    }

    /// Passa a ocupar o espaço de uma resposta de `bytes`. Se for mais do que há livre, ocupa tudo o que há.
    pub fn resize(&mut self, bytes: usize) {
        for permit in [&mut self.connection, &mut self.process] {
            let units = units(bytes.saturating_add(OVERHEAD)) as usize;
            let held = permit.num_permits();
            if units <= held {
                drop(permit.split(held - units));
                continue;
            }
            let semaphore = Arc::clone(permit.semaphore());
            let more = (units - held).min(semaphore.available_permits());
            if let Some(more) = u32::try_from(more)
                .ok()
                .and_then(|more| try_acquire(&semaphore, more))
            {
                permit.merge(more);
            }
        }
    }
}

fn semaphore(bytes: usize) -> Arc<Semaphore> {
    Arc::new(Semaphore::new(bytes / UNIT))
}

async fn acquire(semaphore: &Arc<Semaphore>, units: u32) -> Option<OwnedSemaphorePermit> {
    let permit = Arc::clone(semaphore).acquire_many_owned(units);
    // Nenhum semáforo daqui é fechado.
    permit.await.ok()
}

fn try_acquire(semaphore: &Arc<Semaphore>, units: u32) -> Option<OwnedSemaphorePermit> {
    Arc::clone(semaphore).try_acquire_many_owned(units).ok()
}

/// O que uma resposta reserva. Uma que não caiba na conexão a ocupa inteira.
fn answer_units(bytes: usize) -> u32 {
    units(bytes.saturating_add(OVERHEAD).min(ANSWERS_MAX))
}

fn units(bytes: usize) -> u32 {
    u32::try_from(bytes.div_ceil(UNIT)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use tokio::time::Instant;

    use super::*;
    use crate::{config::Config, protocol::max_tool_reply, tools::max_text};

    /// Maior resposta com este limite de saída.
    fn largest(limit: u64) -> usize {
        max_tool_reply(max_text(limit))
    }

    /// O mesmo, com o limite padrão.
    fn standard() -> usize {
        let config = Config::from_lookup(|name| (name == "WLM_MODE").then(|| "single".into()));
        largest(config.unwrap().tool_max_output)
    }

    impl Backlog {
        fn free(&self) -> [usize; 2] {
            [&self.requests, &self.answers].map(|it| it.available_permits() * UNIT)
        }
    }

    fn connections(count: usize) -> (ProcessBacklog, Vec<Backlog>) {
        let connections = (0..count).map(|_| Backlog::default()).collect();
        (ProcessBacklog::default(), connections)
    }

    /// `None` se não houver espaço agora.
    async fn try_answer(
        connection: &Backlog,
        process: &ProcessBacklog,
        max: usize,
    ) -> Option<Space> {
        let answer = connection.answer(process, max);
        timeout(Duration::from_millis(1), answer).await.ok()?
    }

    async fn answer_now(connection: &Backlog, process: &ProcessBacklog) -> Option<Space> {
        try_answer(connection, process, standard()).await
    }

    /// Tudo o que uma conexão consegue ocupar agora.
    async fn fill(connection: &Backlog, process: &ProcessBacklog, max: usize) -> Vec<Space> {
        let mut held = Vec::new();
        while let Some(space) = try_answer(connection, process, max).await {
            held.push(space);
        }
        held
    }

    /// RF-29: oito respostas com a saída padrão, pelas contas que o transporte usa.
    #[test]
    fn eight_standard_answers_fit_in_a_connection() {
        let each = answer_units(standard()) as usize * UNIT;
        assert!(each >= standard() + OVERHEAD);
        assert!(8 * each <= ANSWERS_MAX, "{each}");
        assert!(9 * each > ANSWERS_MAX, "{each}");
    }

    /// RF-29: quantas tools rodam ao mesmo tempo, por conexão e no processo, em cada
    /// limite de saída. `docs/` repete estes números. Nunca se reserva mais que o
    /// teto do processo, e uma conexão sozinha, mesmo com respostas além do que
    /// reservou, não faz as outras esperarem.
    #[tokio::test(start_paused = true)]
    async fn output_limits_decide_how_many_tools_run() {
        const KIB: u64 = 1024;
        for (limit, by_connection, in_process) in [
            (128 * KIB, 8, 22),
            (256 * KIB, 4, 12),
            (512 * KIB, 2, 6),
            (1024 * KIB, 1, 2),
            (64 * 1024 * KIB, 1, 2),
        ] {
            let max = largest(limit);
            let (process, connections) = connections(40);
            let mut greedy = fill(&connections[0], &process, max).await;
            assert_eq!(greedy.len(), by_connection, "{limit}");
            for space in &mut greedy {
                space.resize(max);
            }
            let other = try_answer(&connections[1], &process, max).await;
            assert!(other.is_some(), "{limit}");
            drop((greedy, other));
            assert_eq!(process.free()[1], PROCESS_MAX);

            let mut held = Vec::new();
            for connection in &connections {
                held.extend(fill(connection, &process, max).await);
            }
            assert_eq!(held.len(), in_process, "{limit}");
            let reserved = held.iter().map(|it| it.process.num_permits() * UNIT);
            assert!(reserved.sum::<usize>() <= PROCESS_MAX, "{limit}");
        }
    }

    #[test]
    fn requests_are_limited_in_both() {
        let (process, connections) = connections(5);
        let mut held = Vec::new();
        for connection in &connections[..4] {
            held.push(connection.request(&process, REQUESTS_MAX).unwrap());
            assert!(connection.request(&process, 1).is_none());
        }
        assert!(connections[4].request(&process, 1).is_none());
        held.pop();
        assert!(connections[4].request(&process, REQUESTS_MAX).is_some());
        drop(held);
        // As respostas não disputam o mesmo espaço.
        assert_eq!(process.free(), [PROCESS_MAX; 2]);
    }

    /// Poucos clientes parados não impedem os outros de receber uma resposta de
    /// cada vez.
    #[tokio::test(start_paused = true)]
    async fn a_connection_without_answers_has_its_own_room() {
        let (process, connections) = connections(14);
        let mut held = Vec::new();
        for stalled in &connections[..3] {
            held.extend(fill(stalled, &process, standard()).await);
        }
        // Uma cheia, outra com o que restava, e a terceira com uma só resposta.
        assert_eq!(held.len(), 8 + 3 + 1);
        for connection in &connections[3..13] {
            let space = answer_now(connection, &process).await.unwrap();
            assert!(answer_now(connection, &process).await.is_none());
            held.push(space);
        }
        assert!(answer_now(&connections[13], &process).await.is_none());
        drop(held);
        assert_eq!(process.free()[1], PROCESS_MAX);
    }

    #[tokio::test(start_paused = true)]
    async fn a_blocked_delivery_does_not_use_that_room() {
        let (process, connections) = connections(2);
        let _general = try_acquire(&process.answers, units(PROCESS_MAX / 2)).unwrap();
        let delivery = connections[0].deliver().await;
        assert!(answer_now(&connections[0], &process).await.is_none());
        assert!(answer_now(&connections[1], &process).await.is_some());
        drop(delivery);
        assert!(answer_now(&connections[0], &process).await.is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn answers_wait_for_other_connections_only_for_a_while() {
        let (process, connections) = connections(23);
        let mut held = Vec::new();
        for connection in &connections[..22] {
            held.push(connection.answer(&process, standard()).await.unwrap());
        }
        let last = &connections[22];
        let started = Instant::now();
        assert!(last.answer(&process, standard()).await.is_none());
        assert_eq!(started.elapsed(), PATIENCE);
        // A própria conexão continua com o espaço dela.
        assert_eq!(last.free(), [REQUESTS_MAX, ANSWERS_MAX]);
        let (space, ()) = tokio::join!(last.answer(&process, standard()), async {
            tokio::time::sleep(PATIENCE / 2).await;
            held.pop();
        });
        assert!(space.is_some());
    }

    #[tokio::test]
    async fn space_follows_the_size_of_the_answer() {
        let (process, connections) = connections(1);
        let mut space = connections[0].answer(&process, standard()).await.unwrap();
        for (bytes, held) in [
            (1, OVERHEAD + UNIT),
            (300 * 1024, 300 * 1024 + OVERHEAD),
            (10 * ANSWERS_MAX, ANSWERS_MAX),
        ] {
            space.resize(bytes);
            assert_eq!(connections[0].free()[1], ANSWERS_MAX - held);
        }
        assert_eq!(process.free()[1], PROCESS_MAX / 2);
        drop(space);
        assert_eq!(process.free(), [PROCESS_MAX; 2]);
        assert_eq!(connections[0].free(), [REQUESTS_MAX, ANSWERS_MAX]);
    }
}
