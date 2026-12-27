//! Ponto de entrada: lê a configuração, liga os módulos e trata os sinais.

use std::{fs, io, path::Path, process::ExitCode, time::Duration};

use axum::Router;
use rustix::process::{Resource, getrlimit};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use white_label_mcp::{
    cache::CacheSource,
    config::Config,
    observability::{health, log, requests::RequestLog},
    protocol::NoProcesses,
    transport::{
        self,
        server::{self, Limits},
    },
};

/// Prazo final para o que restar.
const FINAL_GRACE: Duration = Duration::from_secs(2);
/// Prazo para o log sair, se alguém o estiver lendo. Com os 10 s das
/// requisições em andamento, o total é de 13 s.
const LOG_GRACE: Duration = Duration::from_secs(1);

const USAGE: &str = "usage: white-label-mcp [healthcheck | --version]";

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    match arguments.as_slice() {
        [] => start(std::convert::identity),
        [command] if command == "healthcheck" => healthcheck(),
        [command] if command == "--version" => {
            println!("white-label-mcp {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

/// Escreve os últimos eventos ao sair de escopo, inclusive em um panic.
struct FlushLog;

impl Drop for FlushLog {
    fn drop(&mut self) {
        log::flush(LOG_GRACE);
    }
}

/// `extend` recebe as rotas prontas. Só os testes acrescentam uma.
fn start(extend: impl FnOnce(Router) -> Router) -> ExitCode {
    let _flush = FlushLog;
    log::install_panic_hook();
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            log::error("invalid_config")
                .field("variable", error.variable)
                .field("error", error.reason)
                .emit();
            return ExitCode::FAILURE;
        }
    };
    log::set_max_level(config.log_level);
    log_configuration(&config);
    match check_root(&config.root).and_then(|()| run(&config, extend)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error("startup_failed")
                .field("error", error.to_string())
                .emit();
            ExitCode::FAILURE
        }
    }
}

/// Registra o que ajuda a conferir o acesso. Do token, só se existe.
fn log_configuration(config: &Config) {
    let proxies: Vec<_> = config
        .trusted_proxies
        .iter()
        .map(ToString::to_string)
        .collect();
    log::info("configuration")
        .field("root", config.root.to_string_lossy())
        .field("global_token", config.token.is_some())
        .field("allowed_origins", &config.allowed_origins)
        .field("trusted_proxies", proxies)
        .emit();
}

/// Confere se a pasta montada pode ser lida. Vazia, só gera aviso.
fn check_root(root: &Path) -> io::Result<()> {
    let is_empty = || {
        // Listar exige permissão de leitura; abrir o que há dentro, de acesso.
        fs::metadata(root.join("."))?;
        for entry in fs::read_dir(root)? {
            // Itens iniciados por ponto são ignorados em todo o projeto.
            if !entry?.file_name().as_encoded_bytes().starts_with(b".") {
                return Ok(false);
            }
        }
        Ok(true)
    };
    let empty = is_empty().map_err(|error: io::Error| {
        io::Error::new(
            error.kind(),
            format!("WLM_ROOT: cannot read {}: {error}", root.display()),
        )
    })?;
    if empty {
        log::warn("root_empty")
            .field("path", root.to_string_lossy())
            .emit();
    }
    Ok(())
}

/// Atende até `SIGTERM` ou `SIGINT`.
///
/// Uma só thread atende todas as conexões; as leituras de disco têm as suas. Nas
/// medições com 200 clientes, várias threads atenderam menos requisições e
/// gastaram mais CPU, mesmo com núcleos livres.
fn run(config: &Config, extend: impl FnOnce(Router) -> Router) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(config, extend));
    runtime.shutdown_timeout(FINAL_GRACE);
    if result.is_ok() {
        log::info("stopped").emit();
    }
    result
}

async fn serve(config: &Config, extend: impl FnOnce(Router) -> Router) -> io::Result<()> {
    // Antes de escutar: como PID 1, o processo ignoraria um sinal sem tratador.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    // Antes de escutar: uma falha aqui também impede a inicialização.
    let source = CacheSource::new(config)?;
    let listener = TcpListener::bind(config.listen).await.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("WLM_LISTEN: cannot listen on {}: {error}", config.listen),
        )
    })?;
    log::info("listening")
        .field("version", env!("CARGO_PKG_VERSION"))
        .field("address", listener.local_addr()?)
        .emit();

    let (trigger, shutdown) = server::shutdown_channel();
    tokio::spawn(async move {
        let name = tokio::select! {
            _ = terminate.recv() => "SIGTERM",
            _ = interrupt.recv() => "SIGINT",
        };
        // Nesta ordem: o encerramento não pode depender do log.
        trigger.start();
        log::info("stopping").field("signal", name).emit();
    });

    // Até a fase 3, nenhuma tool do usuário é executada.
    let tools = |_client| NoProcesses;
    let app = transport::service(config, source, tools, shutdown.clone(), RequestLog);
    let app = extend(app);
    let limits = Limits {
        connections: connection_limit(config.connection_max),
        ..Limits::default()
    };
    let interrupted = server::serve(listener, app, shutdown, limits).await;
    if interrupted > 0 {
        log::warn("requests_interrupted")
            .field("connections", interrupted)
            .emit();
    }
    Ok(())
}

/// Conexões que o limite de arquivos abertos do processo comporta, até `wanted`.
fn connection_limit(wanted: usize) -> usize {
    let open_files = getrlimit(Resource::Nofile).current;
    let limit = server::connections_for(wanted, open_files);
    if limit < wanted {
        log::warn("connection_max_reduced")
            .field("configured", wanted)
            .field("effective", limit)
            .field("open_files", open_files)
            .emit();
    }
    limit
}

fn healthcheck() -> ExitCode {
    let result = Config::listen_from_env()
        .map_err(|error| error.to_string())
        .and_then(|listen| health::check(listen).map_err(|error| error.to_string()));
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::{SocketAddr, TcpStream},
        os::unix::fs::PermissionsExt,
        process::{Child, ChildStdout, Command, Stdio},
        time::Instant,
    };

    use axum::{body::Body, routing::post};
    use rustix::process::{Pid, Signal, kill_process};
    use serde_json::Value;
    use tempfile::TempDir;

    const CHILD: &str = "WLM_TEST_CHILD";
    const LIMIT: Duration = Duration::from_secs(5);

    /// Não é um teste: é o servidor que os testes abaixo iniciam em outro
    /// processo, com uma rota a mais, que só responde quando o corpo termina.
    #[test]
    fn child_server() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let echo = post(|body: Body| async {
            log::info("echo_started").emit();
            axum::body::to_bytes(body, 1024).await.unwrap()
        });
        let success = start(|app| app.route("/echo", echo)) == ExitCode::SUCCESS;
        std::process::exit(if success { 0 } else { 1 });
    }

    struct Server {
        process: Child,
        output: BufReader<ChildStdout>,
        _root: TempDir,
    }

    impl Server {
        fn start(listen: &str) -> Self {
            Self::start_with(&[("WLM_LISTEN", listen)])
        }

        /// Inicia só com as variáveis `WLM_*` informadas, em uma pasta vazia.
        fn start_with(variables: &[(&str, &str)]) -> Self {
            let root = TempDir::new().unwrap();
            let mut command = Command::new(std::env::current_exe().unwrap());
            // Só as do servidor: a medição de cobertura depende das demais.
            for (name, _) in std::env::vars_os() {
                let text = name.to_string_lossy();
                if text.starts_with("WLM_") || text == "TRUSTED_PROXIES" {
                    command.env_remove(&name);
                }
            }
            let mut process = command
                .args(["--exact", "tests::child_server", "--nocapture"])
                .env(CHILD, "1")
                .env("WLM_ROOT", root.path())
                .env("WLM_LISTEN", "127.0.0.1:0")
                .envs(variables.iter().copied())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let output = BufReader::new(process.stdout.take().unwrap());
            Self {
                process,
                output,
                _root: root,
            }
        }

        /// Lê a saída até o evento pedido.
        fn wait_event(&mut self, event: &str) -> Value {
            loop {
                let mut line = String::new();
                assert!(
                    self.output.read_line(&mut line).unwrap() > 0,
                    "a saída terminou sem o evento `{event}`"
                );
                // O executor de testes escreve texto antes do primeiro evento.
                let json = line.find('{').map(|start| &line[start..]);
                if let Some(value) = json.and_then(|json| serde_json::from_str::<Value>(json).ok())
                    && value["event"] == event
                {
                    return value;
                }
            }
        }

        fn wait_address(&mut self) -> SocketAddr {
            let event = self.wait_event("listening");
            event["address"].as_str().unwrap().parse().unwrap()
        }

        fn signal(&self, signal: Signal) {
            kill_process(Pid::from_child(&self.process), signal).unwrap();
        }

        fn exit_code(&mut self) -> Option<i32> {
            self.process.wait().unwrap().code()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.process.kill();
            let _ = self.process.wait();
        }
    }

    fn connect(address: SocketAddr) -> TcpStream {
        let stream = TcpStream::connect_timeout(&address, LIMIT).unwrap();
        stream.set_read_timeout(Some(LIMIT)).unwrap();
        stream
    }

    #[test]
    fn sigterm_waits_for_the_request_in_progress_and_exits_with_zero() {
        let mut server = Server::start("127.0.0.1:0");
        let address = server.wait_address();
        assert_ne!(address.port(), 0);
        health::check(address).unwrap();

        let mut unused = connect(address);
        let mut busy = connect(address);
        busy.write_all(b"POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\n\r\n")
            .unwrap();
        server.wait_event("echo_started");

        server.signal(Signal::TERM);
        assert_eq!(server.wait_event("stopping")["signal"], "SIGTERM");

        // A conexão sem requisição se fecha na hora, e nenhuma nova é aceita.
        assert_eq!(unused.read(&mut [0; 16]).unwrap(), 0);
        let started = Instant::now();
        while TcpStream::connect_timeout(&address, LIMIT).is_ok() {
            assert!(started.elapsed() < LIMIT, "ainda aceita conexões");
            std::thread::sleep(Duration::from_millis(10));
        }

        // A requisição em andamento termina normalmente.
        assert!(server.process.try_wait().unwrap().is_none());
        busy.write_all(b"done").unwrap();
        let mut response = String::new();
        busy.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
        assert!(response.ends_with("\r\n\r\ndone"), "{response}");

        server.wait_event("stopped");
        assert_eq!(server.exit_code(), Some(0));
    }

    #[test]
    fn sigint_also_stops_cleanly() {
        let mut server = Server::start("127.0.0.1:0");
        server.wait_address();
        server.signal(Signal::INT);
        server.wait_event("stopped");
        assert_eq!(server.exit_code(), Some(0));
    }

    #[test]
    fn invalid_configuration_stops_the_startup_and_names_the_variable() {
        let mut server = Server::start("nowhere");
        assert_eq!(
            server.wait_event("invalid_config")["variable"],
            "WLM_LISTEN"
        );
        assert_eq!(server.exit_code(), Some(1));
    }

    #[test]
    fn startup_logs_the_effective_proxies_and_warns_about_the_empty_root() {
        let mut server = Server::start_with(&[
            ("TRUSTED_PROXIES", "172.30.0.2, 10.1.0.0/16"),
            ("WLM_TOKEN", "s3cret"),
        ]);
        let event = server.wait_event("configuration");
        assert_eq!(
            event["trusted_proxies"],
            serde_json::json!(["172.30.0.2/32", "10.1.0.0/16"])
        );
        assert_eq!(event["global_token"], true);
        assert!(!event.to_string().contains("s3cret"));
        assert_eq!(server.wait_event("root_empty")["level"], "warn");
        assert_eq!(server.wait_event("mode")["mode"], "single");
        health::check(server.wait_address()).unwrap();
    }

    /// 010 RF-14 e RF-15, com o que os testes por HTTP de `tests/` não cobrem:
    /// tools e o identificador do HTTP+SSE, que vai na URL.
    #[test]
    fn requests_are_logged_without_parameters_or_session() {
        let mut server = Server::start_with(&[("WLM_LOG_LEVEL", "debug")]);
        let address = server.wait_address();
        let mut channel = connect(address);
        channel
            .write_all(b"GET /sse HTTP/1.1\r\nHost: x\r\nAccept: text/event-stream\r\n\r\n")
            .unwrap();
        let mut channel = BufReader::new(channel);
        let messages = loop {
            let mut line = String::new();
            assert!(channel.read_line(&mut line).unwrap() > 0);
            if let Some(path) = line.strip_prefix("data: ") {
                break path.trim().to_owned();
            }
        };
        let session = messages.split_once('=').unwrap().1;
        let event = server.wait_event("request");
        assert_eq!(event["endpoint"], "/sse");
        assert_eq!(event["result"], "accepted");
        assert_eq!(event["client_ip"], "127.0.0.1");

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"absent","arguments":{"text":"s3cret"}}}"#;
        let request = format!(
            "POST {messages} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut response = String::new();
        let mut stream = connect(address);
        stream.write_all(request.as_bytes()).unwrap();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 202"), "{response}");
        let event = server.wait_event("request");
        assert_eq!(event["method"], "tools/call");
        assert_eq!(event["item"], "absent");
        assert_eq!(event["result"], "error");
        assert_eq!(event["protocol_version"], "2024-11-05");

        server.signal(Signal::TERM);
        let mut rest = event.to_string();
        server.output.read_to_string(&mut rest).unwrap();
        assert!(rest.contains(r#""event":"stopped""#), "{rest}");
        assert!(
            !rest.contains("s3cret") && !rest.contains(session),
            "{rest}"
        );
    }

    #[test]
    fn missing_root_stops_the_startup_and_cites_the_path() {
        let mut server = Server::start_with(&[("WLM_ROOT", "/nonexistent/mcp")]);
        let event = server.wait_event("startup_failed");
        assert!(
            event["error"]
                .as_str()
                .unwrap()
                .contains("/nonexistent/mcp")
        );
        assert_eq!(server.exit_code(), Some(1));
    }

    #[test]
    fn root_must_be_a_readable_folder() {
        let root = TempDir::new().unwrap();
        assert!(check_root(root.path()).is_ok());
        let file = root.path().join("file");
        fs::write(&file, "").unwrap();
        assert!(check_root(root.path()).is_ok());
        assert!(check_root(&file).is_err());

        // O usuário root lê mesmo sem permissão.
        if !rustix::process::geteuid().is_root() {
            for mode in [0o000, 0o300, 0o400] {
                fs::set_permissions(root.path(), fs::Permissions::from_mode(mode)).unwrap();
                let error = check_root(root.path()).unwrap_err().to_string();
                assert!(error.contains(root.path().to_str().unwrap()), "{error}");
            }
            fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn address_in_use_stops_the_startup_and_names_the_variable() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut server = Server::start(&taken.local_addr().unwrap().to_string());
        let event = server.wait_event("startup_failed");
        assert!(event["error"].as_str().unwrap().contains("WLM_LISTEN"));
        assert_eq!(server.exit_code(), Some(1));
    }
}
