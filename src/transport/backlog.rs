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

/// Teto de uma conexão, para as requisições e para as respostas. Nas requisições,
/// cabe o maior corpo aceito.
const CONNECTION_MAX: usize = super::body::BODY_MAX;
/// O mesmo para o processo. Somados, os dois tetos dão 8 MiB.
const PROCESS_MAX: usize = 4 * 1024 * 1024;
/// Espaço que uma tool ocupa antes de começar, quando a saída dela pode ser
/// maior. É o limite de saída padrão: aumentar esse limite não reduz quantas
/// tools rodam ao mesmo tempo, mas o que passar daqui só é contado depois.
const ANSWER_MAX: usize = 128 * 1024;
/// O que uma requisição na fila ocupa além do corpo.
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
            requests: semaphore(CONNECTION_MAX),
            answers: semaphore(CONNECTION_MAX),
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
        let units = units((body + OVERHEAD).min(CONNECTION_MAX));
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

    /// Ocupa o espaço de uma resposta com até `limit` bytes. Espera sem prazo pelo
    /// cliente desta conexão e, pelos outros, até [`PATIENCE`]; `None` depois
    /// disso.
    pub async fn answer(&self, process: &ProcessBacklog, limit: usize) -> Option<Space> {
        let units = units(limit.min(ANSWER_MAX));
        let _turn = self.turn.lock().await;
        let connection = acquire(&self.answers, units).await?;
        let alone = async {
            drop(self.delivery.lock().await);
            // Só há tanto espaço quando não há outra resposta nesta conexão.
            let rest = CONNECTION_MAX / UNIT - connection.num_permits();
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
    /// Passa a ocupar `bytes`. Se for mais do que há livre, ocupa tudo o que há.
    pub fn resize(&mut self, bytes: usize) {
        for permit in [&mut self.connection, &mut self.process] {
            let units = units(bytes) as usize;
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

fn units(bytes: usize) -> u32 {
    u32::try_from(bytes.div_ceil(UNIT)).unwrap_or(u32::MAX)
}

#[cfg(test)]
mod tests {
    use tokio::time::Instant;

    use super::*;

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
    async fn answer_now(connection: &Backlog, process: &ProcessBacklog) -> Option<Space> {
        let answer = connection.answer(process, usize::MAX);
        timeout(Duration::from_millis(1), answer).await.ok()?
    }

    #[test]
    fn requests_are_limited_in_both() {
        let (process, connections) = connections(5);
        let mut held = Vec::new();
        for connection in &connections[..4] {
            held.push(connection.request(&process, CONNECTION_MAX).unwrap());
            assert!(connection.request(&process, 1).is_none());
        }
        assert!(connections[4].request(&process, 1).is_none());
        held.pop();
        assert!(connections[4].request(&process, CONNECTION_MAX).is_some());
        drop(held);
        // As respostas não disputam o mesmo espaço.
        assert_eq!(process.free(), [PROCESS_MAX; 2]);
    }

    /// Poucos clientes parados não impedem os outros de receber uma resposta de
    /// cada vez.
    #[tokio::test(start_paused = true)]
    async fn a_connection_without_answers_has_its_own_room() {
        let (process, connections) = connections(18);
        let mut held = Vec::new();
        for stalled in &connections[..3] {
            while let Some(space) = answer_now(stalled, &process).await {
                held.push(space);
            }
        }
        // Duas com 1 MiB cada, e a terceira com uma só resposta.
        assert_eq!(held.len(), 17);
        for connection in &connections[3..] {
            let space = answer_now(connection, &process).await.unwrap();
            assert!(answer_now(connection, &process).await.is_none());
            held.push(space);
        }
        assert_eq!(process.free()[1], 0);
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
        let (process, connections) = connections(33);
        let mut held = Vec::new();
        for connection in &connections[..32] {
            held.push(connection.answer(&process, usize::MAX).await.unwrap());
        }
        let last = &connections[32];
        let started = Instant::now();
        assert!(last.answer(&process, 1).await.is_none());
        assert_eq!(started.elapsed(), PATIENCE);
        // A própria conexão continua com o espaço dela.
        assert_eq!(last.free(), [CONNECTION_MAX; 2]);
        let (space, ()) = tokio::join!(last.answer(&process, 1), async {
            tokio::time::sleep(PATIENCE / 2).await;
            held.pop();
        });
        assert!(space.is_some());
    }

    #[tokio::test]
    async fn space_follows_the_size_of_the_answer() {
        let (process, connections) = connections(1);
        let mut space = connections[0].answer(&process, usize::MAX).await.unwrap();
        for (bytes, held) in [
            (1, UNIT),
            (300 * 1024, 300 * 1024),
            (10 * CONNECTION_MAX, CONNECTION_MAX),
        ] {
            space.resize(bytes);
            assert_eq!(connections[0].free()[1], CONNECTION_MAX - held);
        }
        assert_eq!(process.free()[1], PROCESS_MAX / 2);
        drop(space);
        assert_eq!(process.free(), [PROCESS_MAX; 2]);
        assert_eq!(connections[0].free(), [CONNECTION_MAX; 2]);
    }
}
