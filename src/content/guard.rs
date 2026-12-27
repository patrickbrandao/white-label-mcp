//! O que já se soube do acesso a cada servidor MCP.
//!
//! O Git e muitos editores apagam e recriam um arquivo em vez de trocá-lo. Sem
//! esta memória, `server.yaml` ausente por um instante abriria um servidor
//! protegido (005 RF-17). Ela sobrevive à liberação do cache, porque a troca pode
//! ocorrer com o servidor ocioso, e guarda só um nome de arquivo e um de variável
//! por servidor, nunca o token.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

use super::disk::Stamp;

/// Tempo que o arquivo de um servidor protegido fica ausente até a remoção ser
/// aceita. Qualquer outra mudança na pasta reinicia a contagem: ela pode estar
/// sendo recriada.
pub const ABSENCE: Duration = Duration::from_secs(5);

/// Um registro por servidor MCP já aberto.
#[derive(Default)]
pub struct Guards(Mutex<HashMap<Box<str>, Guard>>);

enum Guard {
    /// O acesso aberto foi confirmado.
    Open,
    Protected {
        /// Arquivo de onde veio a proteção.
        file: Box<str>,
        /// Variável citada em `token.env`.
        variable: Option<Box<str>>,
        /// Desde quando o arquivo falta, e a versão da pasta nesse momento.
        missing: Option<(Instant, Option<Stamp>)>,
    },
}

/// O que se sabe de um servidor cujo arquivo não está no disco.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Known {
    /// Nunca foi aberto neste processo.
    Nothing,
    Open,
    /// Tinha um arquivo com token, ou que não pôde ser lido.
    Protected,
    /// Idem, e a falta dele já foi notada.
    Missing,
}

impl Guards {
    fn lock(&self) -> MutexGuard<'_, HashMap<Box<str>, Guard>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn known(&self, server: &str) -> Known {
        match self.lock().get(server) {
            None => Known::Nothing,
            Some(Guard::Open) => Known::Open,
            Some(Guard::Protected { missing: None, .. }) => Known::Protected,
            Some(Guard::Protected { .. }) => Known::Missing,
        }
    }

    /// `file` declara um token ou não pôde ser interpretado.
    pub fn protect(&self, server: &str, file: &str, variable: Option<&str>) {
        let guard = Guard::Protected {
            file: file.into(),
            variable: variable.map(Into::into),
            missing: None,
        };
        self.lock().insert(server.into(), guard);
    }

    /// `file`, ou a falta de um, não pede token. O acesso pode ser aberto?
    ///
    /// Sim, se foi o próprio arquivo que protegia o servidor que mudou, ou se ele
    /// falta há [`ABSENCE`].
    pub fn may_open(&self, server: &str, file: Option<&str>, folder: Option<Stamp>) -> bool {
        let mut guards = self.lock();
        if let Some(Guard::Protected {
            file: protector,
            missing,
            ..
        }) = guards.get_mut(server)
            && file != Some(&**protector)
        {
            let now = Instant::now();
            match missing {
                Some((since, seen)) if *seen == folder => {
                    if now - *since < ABSENCE {
                        return false;
                    }
                }
                _ => {
                    *missing = Some((now, folder));
                    return false;
                }
            }
        }
        guards.insert(server.into(), Guard::Open);
        true
    }

    /// A pasta do servidor não existe. Se ela voltar, nada do que se viu na
    /// anterior confirma a falta do arquivo.
    pub fn folder_missing(&self, server: &str) {
        let mut guards = self.lock();
        match guards.get_mut(server) {
            Some(Guard::Open) => drop(guards.remove(server)),
            Some(Guard::Protected { missing, .. }) => *missing = None,
            None => {}
        }
    }

    /// Variável que o arquivo do servidor citava, se ele ainda protege.
    pub fn variable(&self, server: &str) -> Option<Box<str>> {
        match self.lock().get(server)? {
            Guard::Protected { variable, .. } => variable.clone(),
            Guard::Open => None,
        }
    }
}
