//! Variáveis de ambiente, validação e valores padrão. Dono da configuração do
//! processo.

use std::{error::Error, ffi::OsString, fmt, net::SocketAddr};

use crate::observability::log::Level;

/// Configuração do processo, já validada.
#[derive(Clone, Debug)]
pub struct Config {
    /// `WLM_LISTEN`: endereço HTTP. A porta 0 escolhe uma livre, informada no
    /// evento `listening` do log.
    pub listen: SocketAddr,
    /// `WLM_LOG_LEVEL`: nível mais detalhado do log.
    pub log_level: Level,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    /// Lê as variáveis por `lookup`, para que os testes não alterem o ambiente.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self, ConfigError> {
        let get = |variable| read(&lookup, variable);
        Ok(Self {
            listen: match get("WLM_LISTEN")? {
                None => SocketAddr::from(([0, 0, 0, 0], 8080)),
                Some(text) => text.parse().map_err(|_| {
                    ConfigError::new("WLM_LISTEN", "expected IP:port, such as 0.0.0.0:8080")
                })?,
            },
            log_level: match get("WLM_LOG_LEVEL")? {
                None => Level::Info,
                Some(text) => text.parse().map_err(|()| {
                    ConfigError::new("WLM_LOG_LEVEL", "expected error, warn, info or debug")
                })?,
            },
        })
    }
}

/// Variável vazia equivale a ausente.
fn read(
    lookup: impl Fn(&str) -> Option<OsString>,
    variable: &'static str,
) -> Result<Option<String>, ConfigError> {
    match lookup(variable) {
        Some(value) if !value.is_empty() => value
            .into_string()
            .map(Some)
            .map_err(|_| ConfigError::new(variable, "expected UTF-8 text")),
        _ => Ok(None),
    }
}

/// Variável com valor inválido. O motivo nunca contém o valor de um token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub variable: &'static str,
    pub reason: String,
}

impl ConfigError {
    fn new(variable: &'static str, reason: impl Into<String>) -> Self {
        Self {
            variable,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.variable, self.reason)
    }
}

impl Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn load(variables: &[(&str, &str)]) -> Result<Config, ConfigError> {
        Config::from_lookup(|name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| OsString::from(value))
        })
    }

    #[test]
    fn absent_and_empty_variables_use_the_defaults() {
        for variables in [&[][..], &[("WLM_LISTEN", ""), ("WLM_LOG_LEVEL", "")]] {
            let config = load(variables).unwrap();
            assert_eq!(config.listen, "0.0.0.0:8080".parse().unwrap());
            assert_eq!(config.log_level, Level::Info);
        }
    }

    #[test]
    fn valid_values_are_read() {
        let config = load(&[("WLM_LISTEN", "[::1]:0"), ("WLM_LOG_LEVEL", "debug")]).unwrap();
        assert_eq!(config.listen, "[::1]:0".parse().unwrap());
        assert_eq!(config.log_level, Level::Debug);
    }

    #[test]
    fn invalid_value_names_the_variable() {
        for (variable, value) in [
            ("WLM_LISTEN", "8080"),
            ("WLM_LISTEN", "localhost:8080"),
            ("WLM_LISTEN", "0.0.0.0:70000"),
            ("WLM_LOG_LEVEL", "verbose"),
        ] {
            let error = load(&[(variable, value)]).unwrap_err();
            assert_eq!(error.variable, variable);
            assert!(error.to_string().contains(variable));
        }
    }

    #[test]
    fn value_that_is_not_utf8_is_invalid() {
        let error = Config::from_lookup(|_| Some(OsString::from_vec(vec![0xff]))).unwrap_err();
        assert_eq!(error.variable, "WLM_LISTEN");
    }
}
