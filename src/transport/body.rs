//! Leitura do corpo da requisição, com limite de tamanho, prazo e teto global.

use std::{future::poll_fn, pin::Pin, sync::Arc, time::Duration};

use axum::{
    body::{Body, Bytes, HttpBody},
    http::StatusCode,
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout_at},
};

/// Maior corpo aceito (004 RF-03).
pub(super) const BODY_MAX: usize = 1024 * 1024;
/// Um corpo até este tamanho não conta no teto global: quase todos são assim, e
/// a soma deles já é contida pelo número de conexões.
pub(super) const SMALL: usize = 16 * 1024;
/// Teto global dos corpos maiores, em leitura ou com a requisição em andamento.
/// Inclui a [`Bodies::reserve`].
const LARGE_TOTAL: usize = 8 * BODY_MAX;
/// Unidade em que o teto é contado.
const UNIT: usize = 1024;
/// Prazo para o cliente enviar mais uma parte do corpo.
const STALLED: Duration = Duration::from_secs(5);

/// Lê os corpos de todas as conexões.
///
/// O espaço é ocupado conforme os bytes chegam. Sozinha, essa regra criaria
/// impasses: vários corpos pela metade ocupariam o teto, cada um à espera dos
/// outros. Por isso há uma reserva, em que cabe um corpo inteiro: quem a obtém
/// sempre pode terminar.
pub(super) struct Bodies {
    shared: Arc<Semaphore>,
    /// Cada permissão vale [`BODY_MAX`]. Só há uma.
    reserve: Arc<Semaphore>,
    /// Prazo para um corpo chegar inteiro (001 RF-06).
    timeout: Duration,
}

/// Corpo lido. Pode ser descartado antes do [`Room`], que deve durar tanto
/// quanto as cópias de partes do corpo, como os argumentos de uma tool.
pub(super) type ReadBody = (Bytes, Room);

/// Parte do teto global em uso.
#[derive(Debug, Default)]
pub(super) enum Room {
    /// Corpo pequeno, que não conta.
    #[default]
    Free,
    /// Permissões de [`Bodies::shared`].
    Shared(OwnedSemaphorePermit),
    /// A de [`Bodies::reserve`].
    Reserve(#[expect(dead_code, reason = "só o descarte importa")] OwnedSemaphorePermit),
}

impl Bodies {
    pub fn new(timeout: Duration) -> Self {
        Self {
            shared: Arc::new(Semaphore::new((LARGE_TOTAL - BODY_MAX) / UNIT)),
            reserve: Arc::new(Semaphore::new(1)),
            timeout,
        }
    }

    /// Lê o corpo inteiro. O erro é o código HTTP: 413 acima do limite, 408 se o
    /// prazo vencer ou o cliente parar de enviar, 503 se o prazo vencer à espera
    /// de lugar e 400 se a conexão falhar.
    pub async fn read(&self, mut body: Body) -> Result<ReadBody, StatusCode> {
        let expected = body.size_hint().exact();
        let expected = match expected.map(usize::try_from) {
            Some(Ok(size)) if size <= BODY_MAX => Some(size),
            Some(_) => return Err(StatusCode::PAYLOAD_TOO_LARGE),
            None => None,
        };
        let deadline = Instant::now() + self.timeout;

        let Some(first) = next(&mut body, deadline).await? else {
            return Ok(ReadBody::default());
        };
        // Quase sempre, tudo chega junto, e nada é copiado.
        if first.len() <= SMALL && expected == Some(first.len()) {
            return Ok((first, Room::default()));
        }
        let mut whole = Vec::new();
        let mut room = Room::default();
        let mut part = Some(first);
        while let Some(bytes) = part {
            let size = whole.len() + bytes.len();
            if size > BODY_MAX {
                return Err(StatusCode::PAYLOAD_TOO_LARGE);
            }
            if size > SMALL {
                self.grow(&mut room, size, deadline).await?;
            }
            if size > whole.capacity() {
                // Nunca pelo tamanho anunciado, que não custa nada ao cliente.
                let wanted = (2 * size).min(expected.unwrap_or(BODY_MAX)).max(size);
                whole.reserve_exact(wanted - whole.len());
            }
            whole.extend_from_slice(&bytes);
            drop(bytes);
            part = next(&mut body, deadline).await?;
        }
        self.leave_reserve(&mut room, whole.len());
        Ok((whole.into(), room))
    }

    /// Ocupa espaço para um corpo que chegou a `size` bytes. Espera, se for
    /// preciso, por espaço comum ou pela reserva, o que vier antes.
    async fn grow(
        &self,
        room: &mut Room,
        size: usize,
        deadline: Instant,
    ) -> Result<(), StatusCode> {
        let held = match room {
            Room::Free => 0,
            Room::Shared(permit) => permit.num_permits(),
            Room::Reserve(_) => return Ok(()),
        };
        let Some(missing @ 1..) = size.checked_sub(held * UNIT) else {
            return Ok(());
        };
        let missing = units(missing);
        let found = async {
            tokio::select! {
                biased;
                permit = Arc::clone(&self.shared).acquire_many_owned(missing) => {
                    permit.map(Room::Shared)
                }
                permit = Arc::clone(&self.reserve).acquire_owned() => permit.map(Room::Reserve),
            }
        };
        match (timeout_at(deadline, found).await, &mut *room) {
            (Ok(Ok(Room::Shared(more))), Room::Shared(permit)) => permit.merge(more),
            // Com a reserva, o que o corpo já ocupava serve aos outros.
            (Ok(Ok(found)), _) => *room = found,
            _ => return Err(StatusCode::SERVICE_UNAVAILABLE),
        }
        Ok(())
    }

    /// Devolve a reserva depois da leitura, se couber no espaço comum: a
    /// requisição pode ser uma tool demorada.
    fn leave_reserve(&self, room: &mut Room, size: usize) {
        if matches!(room, Room::Reserve(_))
            && let Ok(permit) = Arc::clone(&self.shared).try_acquire_many_owned(units(size))
        {
            *room = Room::Shared(permit);
        }
    }

    #[cfg(test)]
    pub fn free(&self) -> usize {
        self.shared.available_permits() * UNIT + self.reserve.available_permits() * BODY_MAX
    }
}

/// Próximo pedaço do corpo; `None` no fim.
async fn next(body: &mut Body, deadline: Instant) -> Result<Option<Bytes>, StatusCode> {
    let frame = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx));
    match timeout_at(deadline.min(Instant::now() + STALLED), frame).await {
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT),
        Ok(None) => Ok(None),
        Ok(Some(Err(_))) => Err(StatusCode::BAD_REQUEST),
        // Os campos depois do corpo não interessam.
        Ok(Some(Ok(frame))) => Ok(Some(frame.into_data().unwrap_or_default())),
    }
}

fn units(bytes: usize) -> u32 {
    // Até 1024: um corpo tem no máximo BODY_MAX.
    u32::try_from(bytes.div_ceil(UNIT)).unwrap_or(u32::MAX)
}
