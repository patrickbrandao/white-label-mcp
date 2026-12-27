//! Ponto de entrada: lê a configuração, liga os módulos e trata os sinais.

use std::{io, process::ExitCode, time::Duration};

use axum::Router;
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use white_label_mcp::{
    config::Config,
    observability::{health, log},
    transport::{self, server},
};

/// Prazo das requisições em andamento após `SIGTERM`.
const REQUEST_GRACE: Duration = Duration::from_secs(10);
/// Prazo final para o que restar, até o total de 13 s.
const FINAL_GRACE: Duration = Duration::from_secs(3);

const USAGE: &str = "usage: white-label-mcp [healthcheck | --version]";

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    match arguments.as_slice() {
        [] => start(transport::router()),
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

fn start(app: Router) -> ExitCode {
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
    match run(&config, app) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            log::error("startup_failed")
                .field("error", error.to_string())
                .emit();
            ExitCode::FAILURE
        }
    }
}

/// Atende até `SIGTERM` ou `SIGINT`.
fn run(config: &Config, app: Router) -> io::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(config, app));
    runtime.shutdown_timeout(FINAL_GRACE);
    if result.is_ok() {
        log::info("stopped").emit();
    }
    result
}

async fn serve(config: &Config, app: Router) -> io::Result<()> {
    // Antes de escutar: como PID 1, o processo ignoraria um sinal sem tratador.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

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
        log::info("stopping").field("signal", name).emit();
        trigger.start();
    });

    let interrupted = server::serve(listener, app, shutdown, REQUEST_GRACE).await;
    if interrupted > 0 {
        log::warn("requests_interrupted")
            .field("connections", interrupted)
            .emit();
    }
    Ok(())
}

fn healthcheck() -> ExitCode {
    let result = Config::from_env()
        .map_err(|error| error.to_string())
        .and_then(|config| health::check(config.listen).map_err(|error| error.to_string()));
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
        process::{Child, ChildStdout, Command, Stdio},
        time::Instant,
    };

    use axum::{body::Body, routing::post};
    use rustix::process::{Pid, Signal, kill_process};
    use serde_json::Value;

    const CHILD: &str = "WLM_TEST_CHILD";
    const LIMIT: Duration = Duration::from_secs(5);

    /// Não é um teste: é o servidor que os testes abaixo iniciam em outro
    /// processo, com uma rota a mais, que só responde quando o corpo termina.
    #[test]
    fn child_server() {
        if std::env::var_os(CHILD).is_none() {
            return;
        }
        let app = transport::router().route(
            "/echo",
            post(|body: Body| async {
                log::info("echo_started").emit();
                axum::body::to_bytes(body, 1024).await.unwrap()
            }),
        );
        let success = start(app) == ExitCode::SUCCESS;
        std::process::exit(if success { 0 } else { 1 });
    }

    struct Server {
        process: Child,
        output: BufReader<ChildStdout>,
    }

    impl Server {
        fn start(listen: &str) -> Self {
            let mut process = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::child_server", "--nocapture"])
                .env(CHILD, "1")
                .env("WLM_LISTEN", listen)
                .env_remove("WLM_LOG_LEVEL")
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let output = BufReader::new(process.stdout.take().unwrap());
            Self { process, output }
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
    fn address_in_use_stops_the_startup_and_names_the_variable() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut server = Server::start(&taken.local_addr().unwrap().to_string());
        let event = server.wait_event("startup_failed");
        assert!(event["error"].as_str().unwrap().contains("WLM_LISTEN"));
        assert_eq!(server.exit_code(), Some(1));
    }
}
