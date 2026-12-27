//! O que já se soube do acesso a cada servidor MCP, e as variáveis que guardam
//! tokens.
//!
//! O Git e muitos editores apagam e recriam um arquivo em vez de trocá-lo. Sem
//! esta memória, `server.yaml` ausente por um instante abriria um servidor
//! protegido (005 RF-17). Ela sobrevive à liberação do cache, porque a troca pode
//! ocorrer com o servidor ocioso, e guarda só um nome de arquivo por servidor,
//! nunca o token.
//!
//! Uma variável citada em `token.env` não sai mais do registro: o ambiente do
//! processo não muda, e o valor dela continua sendo um segredo mesmo que o
//! arquivo mude ou suma (006 RF-13).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use tokio::time::Instant;

use super::disk::Stamp;

/// Tempo que o arquivo de um servidor protegido fica ausente até a remoção ser
/// aceita. Qualquer outra mudança na pasta reinicia a contagem: ela pode estar
/// sendo recriada.
pub const ABSENCE: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct Guards {
    /// Um registro por servidor MCP já aberto.
    servers: Mutex<HashMap<Box<str>, Guard>>,
    /// Nomes das variáveis já citadas em `token.env`, em ordem.
    variables: Mutex<Arc<[Box<str>]>>,
}

enum Guard {
    /// O acesso aberto foi confirmado.
    Open,
    Protected {
        /// Arquivo de onde veio a proteção.
        file: Box<str>,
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
        self.servers.lock().unwrap_or_else(PoisonError::into_inner)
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
    pub fn protect(&self, server: &str, file: &str) {
        let guard = Guard::Protected {
            file: file.into(),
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

    /// Barra a variável até o fim do processo. Quem chama confere se ela existe
    /// no ambiente: é o que limita o tamanho do registro.
    pub fn bar(&self, variable: &str) {
        let mut variables = self.barred();
        if let Err(place) = variables.binary_search_by(|it| (**it).cmp(variable)) {
            let mut all = variables.to_vec();
            all.insert(place, variable.into());
            *variables = all.into();
        }
    }

    /// Variáveis que nenhuma tool pode receber.
    pub fn variables(&self) -> Arc<[Box<str>]> {
        Arc::clone(&self.barred())
    }

    fn barred(&self) -> MutexGuard<'_, Arc<[Box<str>]>> {
        self.variables
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}
