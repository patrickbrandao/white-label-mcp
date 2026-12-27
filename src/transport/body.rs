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
const SMALL: usize = 16 * 1024;
/// Teto global dos corpos maiores, em leitura ou com a requisição em andamento.
const LARGE_TOTAL: usize = 8 * BODY_MAX;
/// Unidade em que o teto é contado.
const UNIT: usize = 1024;

/// Lê os corpos de todas as conexões.
pub(super) struct Bodies {
    large: Arc<Semaphore>,
    /// Prazo para um corpo chegar inteiro (001 RF-06).
    timeout: Duration,
}

/// Corpo lido. Pode ser descartado antes do [`Room`], que deve durar tanto
/// quanto as cópias de partes do corpo, como os argumentos de uma tool.
pub(super) type ReadBody = (Bytes, Room);

/// Parte do teto global em uso. `None` em corpos pequenos.
#[derive(Debug, Default)]
pub(super) struct Room(Option<OwnedSemaphorePermit>);

impl Bodies {
    pub fn new(timeout: Duration) -> Self {
        Self {
            large: Arc::new(Semaphore::new(LARGE_TOTAL / UNIT)),
            timeout,
        }
    }

    /// Lê o corpo inteiro. O erro é o código HTTP: 413 acima do limite, 408 se o
    /// prazo vencer, 503 se ele vencer à espera de lugar e 400 se a conexão
    /// falhar.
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
            if size > SMALL && room.0.is_none() {
                // Sem o tamanho anunciado, reserva o máximo até saber.
                let wanted = expected.unwrap_or(BODY_MAX);
                room = self.reserve(wanted, deadline).await?;
                whole.reserve_exact(expected.unwrap_or(size).saturating_sub(whole.len()));
            }
            whole.extend_from_slice(&bytes);
            drop(bytes);
            part = next(&mut body, deadline).await?;
        }
        room.shrink(whole.len());
        Ok((whole.into(), room))
    }

    async fn reserve(&self, bytes: usize, deadline: Instant) -> Result<Room, StatusCode> {
        let permits = units(bytes);
        let permit = Arc::clone(&self.large).acquire_many_owned(permits);
        match timeout_at(deadline, permit).await {
            Ok(Ok(permit)) => Ok(Room(Some(permit))),
            _ => Err(StatusCode::SERVICE_UNAVAILABLE),
        }
    }

    #[cfg(test)]
    pub fn free(&self) -> usize {
        self.large.available_permits() * UNIT
    }
}

/// Próximo pedaço do corpo; `None` no fim.
async fn next(body: &mut Body, deadline: Instant) -> Result<Option<Bytes>, StatusCode> {
    let frame = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx));
    match timeout_at(deadline, frame).await {
        Err(_) => Err(StatusCode::REQUEST_TIMEOUT),
        Ok(None) => Ok(None),
        Ok(Some(Err(_))) => Err(StatusCode::BAD_REQUEST),
        // Os campos depois do corpo não interessam.
        Ok(Some(Ok(frame))) => Ok(Some(frame.into_data().unwrap_or_default())),
    }
}

impl Room {
    /// Devolve o que passa de `bytes`.
    fn shrink(&mut self, bytes: usize) {
        if let Some(permit) = &mut self.0 {
            let extra = permit.num_permits().saturating_sub(units(bytes) as usize);
            drop(permit.split(extra));
        }
    }
}

fn units(bytes: usize) -> u32 {
    // Até 1024: um corpo tem no máximo BODY_MAX.
    u32::try_from(bytes.div_ceil(UNIT)).unwrap_or(u32::MAX)
}
