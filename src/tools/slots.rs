//! Vagas para executar tools. O limite é de `access`; aqui está só o contrato.

use std::{fmt, net::IpAddr, time::Duration};

/// Limita as tools simultâneas, por IP do cliente e no container (006 RF-17 e
/// RF-18).
pub trait Slots: Send + Sync + 'static {
    /// Vaga ocupada até ser descartada, o que pode ocorrer em uma thread fora do
    /// runtime. Se a tool é interrompida, a vaga só fica livre quando os
    /// processos dela terminam.
    type Permit: Send + 'static;

    /// Espera a vez por até `wait`. Descartar a future deixa a fila.
    fn acquire(
        &self,
        ip: IpAddr,
        wait: Duration,
    ) -> impl Future<Output = Result<Self::Permit, Busy>> + Send;
}

/// Por que não houve vaga.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    /// A fila do container está cheia. É imediato.
    QueueFull,
    /// A espera acabou antes de chegar a vez.
    TimedOut,
}

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::QueueFull => "The server is busy: too many calls are waiting. Try again later.",
            Self::TimedOut => "The server is busy: the call waited too long. Try again later.",
        })
    }
}
