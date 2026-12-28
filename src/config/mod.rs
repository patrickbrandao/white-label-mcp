//! Variáveis de ambiente, validação e valores padrão. Dono da configuração do
//! processo.

mod network;
mod token;
pub mod value;

use std::{
    error::Error,
    ffi::OsString,
    fmt,
    net::SocketAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use ipnet::IpNet;

use crate::observability::log::Level;

pub use token::Token;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;

/// Maior valor aceito para as tools simultâneas.
const TOOLS_MAX: usize = 10_000;
/// Maior valor aceito para as sessões antigas.
const SESSIONS_MAX: usize = 1_000_000;
/// Maior valor aceito para as conexões.
const CONNECTIONS_MAX: usize = 100_000;

/// `WLM_MODE`: como a pasta montada vira servidores MCP.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Auto,
    Single,
    Multi,
}

impl Mode {
    const OPTIONS: [(&str, Self); 3] = [
        ("auto", Self::Auto),
        ("single", Self::Single),
        ("multi", Self::Multi),
    ];
}

/// `WLM_REFRESH_MODE`: como as mudanças nos arquivos são percebidas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshMode {
    Poll,
    Watch,
    Off,
}

impl RefreshMode {
    const OPTIONS: [(&str, Self); 3] = [
        ("poll", Self::Poll),
        ("watch", Self::Watch),
        ("off", Self::Off),
    ];
}

/// Configuração do processo, já validada. As variáveis e os valores padrão são
/// os de `specs/003-pasta-e-configuracao.md`. Tamanhos em bytes.
#[derive(Clone, Debug)]
pub struct Config {
    /// `WLM_ROOT`: pasta montada.
    pub root: PathBuf,
    /// `WLM_LISTEN`: endereço HTTP. A porta 0 escolhe uma livre, informada no
    /// evento `listening` do log.
    pub listen: SocketAddr,
    /// `WLM_MODE`.
    pub mode: Mode,
    /// Token global, de `WLM_TOKEN` ou `WLM_TOKEN_FILE`.
    pub token: Option<Token>,
    /// `WLM_REFRESH_MODE`.
    pub refresh_mode: RefreshMode,
    /// `WLM_REFRESH_INTERVAL`: intervalo entre checagens.
    pub refresh_interval: Duration,
    /// `WLM_IDLE_TIMEOUT`: tempo sem uso até liberar a RAM.
    pub idle_timeout: Duration,
    /// `WLM_CACHE_MAX_BYTES`: teto global do cache.
    pub cache_max_bytes: u64,
    /// `WLM_CACHE_MAX_FILE`: maior arquivo em cache, nunca acima do teto. O
    /// padrão acompanha um teto menor que ele.
    pub cache_max_file: u64,
    /// `WLM_TOOL_TIMEOUT`: tempo máximo de uma tool.
    pub tool_timeout: Duration,
    /// `WLM_TOOL_MAX_OUTPUT`: saída máxima de uma tool.
    pub tool_max_output: u64,
    /// `WLM_TOOL_MAX_PER_IP`: tools simultâneas por IP do cliente.
    pub tool_max_per_ip: usize,
    /// `WLM_TOOL_MAX_TOTAL`: tools simultâneas no container.
    pub tool_max_total: usize,
    /// `WLM_SKILL_TOOLS`: publica skills também como tools.
    pub skill_tools: bool,
    /// `WLM_SESSION_TIMEOUT`: validade de sessão antiga sem uso.
    pub session_timeout: Duration,
    /// `WLM_SESSION_MAX`: sessões antigas simultâneas.
    pub session_max: usize,
    /// `WLM_CONNECTION_MAX`: conexões simultâneas. O limite de arquivos abertos
    /// do processo pode reduzi-lo na inicialização.
    pub connection_max: usize,
    /// `WLM_ALLOWED_ORIGINS`: origens de navegador aceitas, normalizadas como
    /// no cabeçalho `Origin`. Vazia, só valem as locais.
    pub allowed_origins: Vec<String>,
    /// `TRUSTED_PROXIES`: lista efetiva, já com as faixas privadas se a
    /// variável estiver vazia. IPv4 mapeado em IPv6 é convertido em IPv4.
    pub trusted_proxies: Vec<IpNet>,
    /// `WLM_METRICS_LISTEN`: endereço das métricas, se ligadas.
    pub metrics_listen: Option<SocketAddr>,
    /// `WLM_LOG_LEVEL`: nível mais detalhado do log.
    pub log_level: Level,
}

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    /// Lê as variáveis por `lookup`, para que os testes não alterem o ambiente.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self, ConfigError> {
        let env = Variables(lookup);
        let seconds = Duration::from_secs;
        let cache_size = |text: &str| value::size(text, value::CACHE_MAX);
        let tools = |text: &str| value::count(text, TOOLS_MAX);
        let cache_max_bytes = env.get("WLM_CACHE_MAX_BYTES", 16 * MIB, cache_size)?;
        let default_max_file = cache_max_bytes.min(512 * KIB);

        let config = Self {
            root: env
                .raw("WLM_ROOT")
                .map_or_else(|| PathBuf::from("/data"), PathBuf::from),
            listen: listen(&env)?,
            mode: env.get("WLM_MODE", Mode::Auto, |text| {
                value::choice(text, &Mode::OPTIONS)
            })?,
            token: global_token(&env)?,
            refresh_mode: env.get("WLM_REFRESH_MODE", RefreshMode::Poll, |text| {
                value::choice(text, &RefreshMode::OPTIONS)
            })?,
            refresh_interval: env.get("WLM_REFRESH_INTERVAL", seconds(30), value::duration)?,
            idle_timeout: env.get("WLM_IDLE_TIMEOUT", seconds(120), value::duration)?,
            cache_max_bytes,
            cache_max_file: env.get("WLM_CACHE_MAX_FILE", default_max_file, cache_size)?,
            tool_timeout: env.get("WLM_TOOL_TIMEOUT", seconds(30), value::duration)?,
            tool_max_output: env.get("WLM_TOOL_MAX_OUTPUT", 128 * KIB, |text| {
                value::size(text, value::TOOL_OUTPUT_MAX)
            })?,
            tool_max_per_ip: env.get("WLM_TOOL_MAX_PER_IP", 30, tools)?,
            tool_max_total: env.get("WLM_TOOL_MAX_TOTAL", 100, tools)?,
            skill_tools: env.get("WLM_SKILL_TOOLS", true, |text| {
                value::choice(text, &[("true", true), ("false", false)])
            })?,
            session_timeout: env.get("WLM_SESSION_TIMEOUT", seconds(1800), value::duration)?,
            session_max: env.get("WLM_SESSION_MAX", 1000, |text| {
                value::count(text, SESSIONS_MAX)
            })?,
            connection_max: env.get("WLM_CONNECTION_MAX", 1000, |text| {
                value::count(text, CONNECTIONS_MAX)
            })?,
            allowed_origins: network::allowed_origins(&env.text("WLM_ALLOWED_ORIGINS")?)
                .map_err(|reason| ConfigError::new("WLM_ALLOWED_ORIGINS", reason))?,
            trusted_proxies: network::trusted_proxies(&env.text("TRUSTED_PROXIES")?)
                .map_err(|reason| ConfigError::new("TRUSTED_PROXIES", reason))?,
            metrics_listen: env.get("WLM_METRICS_LISTEN", None, |text| address(text).map(Some))?,
            log_level: env.get("WLM_LOG_LEVEL", Level::Info, |text| {
                text.parse()
                    .map_err(|()| format!("{text:?} is not one of: error, warn, info, debug"))
            })?,
        };

        if config.cache_max_file > config.cache_max_bytes {
            return Err(ConfigError::new(
                "WLM_CACHE_MAX_FILE",
                format!(
                    "{} bytes is more than the {} bytes of WLM_CACHE_MAX_BYTES",
                    config.cache_max_file, config.cache_max_bytes
                ),
            ));
        }
        if config.metrics_listen == Some(config.listen) && config.listen.port() != 0 {
            return Err(ConfigError::new(
                "WLM_METRICS_LISTEN",
                format!("{} is already used by WLM_LISTEN", config.listen),
            ));
        }
        Ok(config)
    }

    /// Lê só `WLM_LISTEN`. É o que basta ao subcomando `healthcheck`, que roda
    /// a cada poucos segundos e não deve ler o token.
    pub fn listen_from_env() -> Result<SocketAddr, ConfigError> {
        listen(&Variables(|name: &str| std::env::var_os(name)))
    }
}

/// Acesso às variáveis de ambiente. Variável vazia equivale a ausente.
struct Variables<L>(L);

impl<L: Fn(&str) -> Option<OsString>> Variables<L> {
    fn raw(&self, variable: &str) -> Option<OsString> {
        (self.0)(variable).filter(|value| !value.is_empty())
    }

    /// Texto da variável, vazio se ela estiver ausente.
    fn text(&self, variable: &'static str) -> Result<String, ConfigError> {
        self.raw(variable)
            .unwrap_or_default()
            .into_string()
            .map_err(|_| ConfigError::new(variable, "the value is not UTF-8 text"))
    }

    fn get<T>(
        &self,
        variable: &'static str,
        default: T,
        parse: impl FnOnce(&str) -> Result<T, String>,
    ) -> Result<T, ConfigError> {
        let text = self.text(variable)?;
        if text.is_empty() {
            return Ok(default);
        }
        parse(&text).map_err(|reason| ConfigError::new(variable, reason))
    }
}

fn listen(env: &Variables<impl Fn(&str) -> Option<OsString>>) -> Result<SocketAddr, ConfigError> {
    env.get("WLM_LISTEN", SocketAddr::from(([0; 4], 8080)), address)
}

fn address(text: &str) -> Result<SocketAddr, String> {
    text.parse()
        .map_err(|_| format!("{text:?} is not an IP:port address, such as 0.0.0.0:8080"))
}

/// Qualquer falha impede a inicialização: um erro na configuração do token não
/// pode resultar em servidor aberto.
fn global_token(
    env: &Variables<impl Fn(&str) -> Option<OsString>>,
) -> Result<Option<Token>, ConfigError> {
    let file = env.raw("WLM_TOKEN_FILE");
    if file.is_some() && env.raw("WLM_TOKEN").is_some() {
        return Err(ConfigError::new(
            "WLM_TOKEN",
            "cannot be used together with WLM_TOKEN_FILE",
        ));
    }
    match file {
        Some(path) => Token::from_file(Path::new(&path))
            .map(Some)
            .map_err(|reason| ConfigError::new("WLM_TOKEN_FILE", reason)),
        None => env.get("WLM_TOKEN", None, |text| Token::new(text).map(Some)),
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

    /// Todas as variáveis, com valores válidos e inválidos. As de token têm
    /// testes próprios, e toda pasta é um valor válido de `WLM_ROOT` aqui: a
    /// existência dela é conferida na inicialização.
    const VARIABLES: [(&str, &[&str], &[&str]); 22] = [
        ("WLM_ROOT", &["/srv/mcp", "./data"], &[]),
        (
            "WLM_LISTEN",
            &["127.0.0.1:80", "[::1]:0"],
            &["8080", "localhost:8080", "0.0.0.0:70000", " "],
        ),
        (
            "WLM_MODE",
            &["auto", "single", "multi"],
            &["Single", "many"],
        ),
        ("WLM_TOKEN", &["s3cret"], &["s3cret with spaces", " "]),
        ("WLM_TOKEN_FILE", &[], &["/nonexistent/s3cret", "/"]),
        (
            "WLM_REFRESH_MODE",
            &["poll", "watch", "off"],
            &["none", "POLL"],
        ),
        ("WLM_REFRESH_INTERVAL", &["100ms", "1h"], &["30", "0s"]),
        ("WLM_IDLE_TIMEOUT", &["500ms", "168h"], &["-1s", "169h"]),
        (
            "WLM_CACHE_MAX_BYTES",
            &["1KiB", "16384MiB"],
            &["0MiB", "16385MiB"],
        ),
        ("WLM_CACHE_MAX_FILE", &["1KiB", "16MiB"], &["1024", "17MiB"]),
        ("WLM_TOOL_TIMEOUT", &["5s", "10m"], &["0ms", "1d"]),
        (
            "WLM_TOOL_MAX_OUTPUT",
            &["1KiB", "64MiB"],
            &["128KB", "65MiB"],
        ),
        ("WLM_TOOL_MAX_PER_IP", &["1", "10000"], &["0", "10001"]),
        ("WLM_TOOL_MAX_TOTAL", &["1", "10000"], &["-5", "many"]),
        ("WLM_SKILL_TOOLS", &["true", "false"], &["yes", "1"]),
        ("WLM_SESSION_TIMEOUT", &["1m", "24h"], &["30min", "0h"]),
        ("WLM_SESSION_MAX", &["1", "1000000"], &["0", "1000001"]),
        ("WLM_CONNECTION_MAX", &["1", "100000"], &["0", "100001"]),
        (
            "WLM_ALLOWED_ORIGINS",
            &["https://a.example, http://b:3000", " "],
            &["*", "a.example"],
        ),
        (
            "TRUSTED_PROXIES",
            &["172.30.0.2, fd00::/8", " "],
            &["10.0.0.0/33", "proxy"],
        ),
        (
            "WLM_METRICS_LISTEN",
            &["0.0.0.0:9090"],
            &["9090", "0.0.0.0:8080"],
        ),
        (
            "WLM_LOG_LEVEL",
            &["error", "warn", "info", "debug"],
            &["verbose", "INFO"],
        ),
    ];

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
        let empty = VARIABLES.map(|(variable, ..)| (variable, ""));
        for variables in [&[][..], &empty] {
            let config = load(variables).unwrap();
            assert_eq!(config.root, Path::new("/data"));
            assert_eq!(config.listen, "0.0.0.0:8080".parse().unwrap());
            assert_eq!(config.mode, Mode::Auto);
            assert!(config.token.is_none());
            assert_eq!(config.refresh_mode, RefreshMode::Poll);
            assert_eq!(config.refresh_interval, Duration::from_secs(30));
            assert_eq!(config.idle_timeout, Duration::from_secs(2 * 60));
            assert_eq!(config.cache_max_bytes, 16 * 1024 * 1024);
            assert_eq!(config.cache_max_file, 512 * 1024);
            assert_eq!(config.tool_timeout, Duration::from_secs(30));
            assert_eq!(config.tool_max_output, 128 * 1024);
            assert_eq!(config.tool_max_per_ip, 30);
            assert_eq!(config.tool_max_total, 100);
            assert!(config.skill_tools);
            assert_eq!(config.session_timeout, Duration::from_secs(30 * 60));
            assert_eq!(config.session_max, 1000);
            assert_eq!(config.connection_max, 1000);
            assert!(config.allowed_origins.is_empty());
            assert_eq!(config.trusted_proxies.len(), 20);
            assert_eq!(config.metrics_listen, None);
            assert_eq!(config.log_level, Level::Info);
        }
    }

    #[test]
    fn valid_values_are_accepted() {
        for (variable, valid, _) in VARIABLES {
            for value in valid {
                let result = load(&[(variable, value)]);
                assert!(result.is_ok(), "{variable}={value}: {result:?}");
            }
        }
    }

    #[test]
    fn invalid_value_names_the_variable_and_never_shows_a_token() {
        for (variable, _, invalid) in VARIABLES {
            for value in invalid {
                let error = load(&[(variable, value)])
                    .expect_err(&format!("{variable}={value} deveria ser recusado"));
                assert_eq!(error.variable, variable);
                assert!(error.to_string().starts_with(variable));
                assert!(!error.to_string().contains("s3cret"));
            }
        }
    }

    #[test]
    fn each_value_reaches_its_field() {
        let config = load(&[
            ("WLM_ROOT", "/srv/mcp"),
            ("WLM_LISTEN", "[::1]:0"),
            ("WLM_MODE", "multi"),
            ("WLM_TOKEN", "s3cret"),
            ("WLM_REFRESH_MODE", "watch"),
            ("WLM_REFRESH_INTERVAL", "1s"),
            ("WLM_IDLE_TIMEOUT", "2s"),
            ("WLM_CACHE_MAX_BYTES", "4MiB"),
            ("WLM_CACHE_MAX_FILE", "3KiB"),
            ("WLM_TOOL_TIMEOUT", "3s"),
            ("WLM_TOOL_MAX_OUTPUT", "5KiB"),
            ("WLM_TOOL_MAX_PER_IP", "6"),
            ("WLM_TOOL_MAX_TOTAL", "7"),
            ("WLM_SKILL_TOOLS", "false"),
            ("WLM_SESSION_TIMEOUT", "4s"),
            ("WLM_SESSION_MAX", "8"),
            ("WLM_CONNECTION_MAX", "9"),
            ("WLM_ALLOWED_ORIGINS", "https://a.example"),
            ("TRUSTED_PROXIES", "172.30.0.2/32"),
            ("WLM_METRICS_LISTEN", "127.0.0.1:9090"),
            ("WLM_LOG_LEVEL", "debug"),
        ])
        .unwrap();
        assert_eq!(config.root, Path::new("/srv/mcp"));
        assert_eq!(config.listen, "[::1]:0".parse().unwrap());
        assert_eq!(config.mode, Mode::Multi);
        assert_eq!(config.token.as_ref().unwrap().expose(), "s3cret");
        assert_eq!(config.refresh_mode, RefreshMode::Watch);
        assert_eq!(config.refresh_interval, Duration::from_secs(1));
        assert_eq!(config.idle_timeout, Duration::from_secs(2));
        assert_eq!(config.cache_max_bytes, 4 * 1024 * 1024);
        assert_eq!(config.cache_max_file, 3 * 1024);
        assert_eq!(config.tool_timeout, Duration::from_secs(3));
        assert_eq!(config.tool_max_output, 5 * 1024);
        assert_eq!(config.tool_max_per_ip, 6);
        assert_eq!(config.tool_max_total, 7);
        assert!(!config.skill_tools);
        assert_eq!(config.session_timeout, Duration::from_secs(4));
        assert_eq!(config.session_max, 8);
        assert_eq!(config.connection_max, 9);
        assert_eq!(config.allowed_origins, ["https://a.example"]);
        assert_eq!(config.trusted_proxies, ["172.30.0.2/32".parse().unwrap()]);
        assert_eq!(
            config.metrics_listen,
            Some("127.0.0.1:9090".parse().unwrap())
        );
        assert_eq!(config.log_level, Level::Debug);
        assert!(!format!("{config:?}").contains("s3cret"));
    }

    #[test]
    fn invalid_proxy_prefix_is_cited() {
        let error = load(&[("TRUSTED_PROXIES", "10.0.0.0/33")]).unwrap_err();
        assert!(error.to_string().contains("10.0.0.0/33"));
    }

    #[test]
    fn token_comes_from_the_variable_or_from_the_file_but_not_both() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let path = file.path().to_str().unwrap();
        std::fs::write(path, "s3cret\n").unwrap();

        let config = load(&[("WLM_TOKEN", ""), ("WLM_TOKEN_FILE", path)]).unwrap();
        assert_eq!(config.token.unwrap().expose(), "s3cret");

        // Vale mesmo que o arquivo não sirva.
        for path in [path, "/nonexistent"] {
            let error = load(&[("WLM_TOKEN", "s3cret"), ("WLM_TOKEN_FILE", path)]).unwrap_err();
            assert_eq!(error.variable, "WLM_TOKEN");
            assert!(error.reason.contains("WLM_TOKEN_FILE"));
            assert!(!error.to_string().contains("s3cret"));
        }

        std::fs::write(path, "\n").unwrap();
        let error = load(&[("WLM_TOKEN_FILE", path)]).unwrap_err();
        assert_eq!(error.variable, "WLM_TOKEN_FILE");
    }

    #[test]
    fn default_largest_file_follows_a_smaller_cache() {
        for (total, expected) in [("1KiB", 1), ("256KiB", 256), ("512KiB", 512), ("1MiB", 512)] {
            for informed in [&[][..], &[("WLM_CACHE_MAX_FILE", "")]] {
                let variables = [&[("WLM_CACHE_MAX_BYTES", total)], informed].concat();
                assert_eq!(load(&variables).unwrap().cache_max_file, expected * KIB);
            }
        }
    }

    #[test]
    fn informed_largest_file_above_the_cache_is_invalid() {
        let load = |file| {
            load(&[
                ("WLM_CACHE_MAX_BYTES", "256KiB"),
                ("WLM_CACHE_MAX_FILE", file),
            ])
        };
        assert_eq!(load("256KiB").unwrap().cache_max_file, 256 * KIB);
        // Vale também para o próprio valor padrão, se informado.
        for file in ["257KiB", "512KiB"] {
            let error = load(file).unwrap_err();
            assert_eq!(error.variable, "WLM_CACHE_MAX_FILE");
            assert!(error.reason.contains("WLM_CACHE_MAX_BYTES"));
        }
    }

    #[test]
    fn both_addresses_may_ask_for_a_free_port() {
        let free = "127.0.0.1:0";
        assert!(load(&[("WLM_LISTEN", free), ("WLM_METRICS_LISTEN", free)]).is_ok());
    }

    #[test]
    fn only_the_root_may_have_a_value_that_is_not_utf8() {
        let load = |variable: &str| {
            Config::from_lookup(|name| {
                (name == variable).then(|| OsString::from_vec(b"/s3cret\xff".to_vec()))
            })
        };
        for (variable, ..) in VARIABLES {
            match load(variable) {
                Ok(_) => assert_eq!(variable, "WLM_ROOT"),
                Err(error) => {
                    assert_eq!(error.variable, variable);
                    assert!(!error.to_string().contains("s3cret"));
                }
            }
        }
    }
}
