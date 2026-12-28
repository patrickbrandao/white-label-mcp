//! Ponto de entrada: lê a configuração, liga os módulos e trata os sinais.

use std::{
    fs, io,
    net::{IpAddr, SocketAddr},
    path::Path,
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use axum::Router;
use rustix::process::{Resource, getrlimit};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use white_label_mcp::{
    access::{self, ClientIp, ToolSlots},
    cache::CacheSource,
    config::Config,
    observability::{
        health, log,
        metrics::{self, Metrics, Snapshot, ToolStats},
        requests::RequestLog,
    },
    tools::{self, Slots, Tools},
    transport::{
        self,
        server::{self, Limits, Shutdown},
    },
};

/// Prazo final para o que restar.
const FINAL_GRACE: Duration = Duration::from_secs(2);
/// Prazo para o log sair, se alguém o estiver lendo. Com os 10 s das
/// requisições em andamento, o total é de 13 s.
const LOG_GRACE: Duration = Duration::from_secs(1);

/// Conexões simultâneas nas métricas. Quem consulta é um só, ou poucos.
const METRICS_CONNECTIONS: usize = 8;
/// Arquivos reservados por tool simultânea. Em execução, ela ocupa dois: a saída
/// padrão e a de erro. Durante a criação são até sete, mas só oito tools são
/// criadas ao mesmo tempo; o que faltar cabe na reserva do próprio servidor.
const FILES_PER_TOOL: u64 = 4;

const USAGE: &str = "usage: white-label-mcp [healthcheck | --version]";

fn main() -> ExitCode {
    // Antes de tudo: o ambiente pode ter tokens.
    if let Err(error) = hide_process() {
        let _flush = FlushLog;
        log::error("startup_failed")
            .field("error", format!("cannot turn off `dumpable`: {error}"))
            .emit();
        return ExitCode::FAILURE;
    }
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

/// Impede que as tools, que rodam com o mesmo usuário, leiam o ambiente e a
/// memória do servidor por `/proc` ou `ptrace` (006 RF-14). Vale só para este
/// processo: a tool o recupera ao executar o próprio comando.
///
/// Sem isso, os tokens ficariam expostos; por isso a falha é fatal.
fn hide_process() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{DumpableBehavior, set_dumpable_behavior};
        set_dumpable_behavior(DumpableBehavior::NotDumpable)?;
    }
    Ok(())
}

/// Só páginas pequenas neste processo. Onde o sistema usa as de 2 MB por conta
/// própria, ele troca por uma delas um trecho com partes sem uso, e a RAM cresce
/// até 2 MB de uma vez. As tools herdam a escolha: `posix_spawn` não permite
/// desfazê-la só nelas. Uma falha não impede o serviço.
fn refuse_huge_pages() {
    #[cfg(target_os = "linux")]
    let _ = rustix::thread::disable_transparent_huge_pages(true);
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
    refuse_huge_pages();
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
    // As tools que restarem e as threads do runtime dividem o mesmo prazo.
    let end = Instant::now() + FINAL_GRACE;
    tools::close(FINAL_GRACE);
    runtime.shutdown_timeout(end.saturating_duration_since(Instant::now()));
    if result.is_ok() {
        log::info("stopped").emit();
    }
    result
}

/// Liga o limite de `access` ao executor de `tools`, que não se conhecem.
struct ClientSlots(ToolSlots);

impl Slots for ClientSlots {
    type Permit = access::Permit;

    async fn acquire(&self, ip: IpAddr, wait: Duration) -> Result<Self::Permit, tools::Busy> {
        self.0.acquire(ip, wait).await.map_err(|busy| match busy {
            access::Busy::QueueFull => tools::Busy::QueueFull,
            access::Busy::TimedOut => tools::Busy::TimedOut,
        })
    }
}

async fn serve(config: &Config, extend: impl FnOnce(Router) -> Router) -> io::Result<()> {
    // Antes de escutar: como PID 1, o processo ignoraria um sinal sem tratador.
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;

    // Antes de escutar: uma falha aqui também impede a inicialização.
    let source = CacheSource::new(config)?;
    let listener = bind("WLM_LISTEN", config.listen).await?;
    let metrics_listener = match config.metrics_listen {
        Some(address) => Some(bind("WLM_METRICS_LISTEN", address).await?),
        None => None,
    };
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

    let slots = ToolSlots::new(config.tool_max_per_ip, config.tool_max_total);
    let tools = Tools::new(ClientSlots(slots));
    let runners = tools.clone();
    let runner = move |client: ClientIp| runners.runner(client.ip);
    let metrics = metrics_listener.as_ref().map(|_| Arc::default());
    let observer = RequestLog {
        metrics: metrics.clone(),
    };
    let cache = source.clone();
    let (app, sessions) =
        transport::counted_service(config, source, runner, shutdown.clone(), observer);
    let app = extend(app);
    let connections = Arc::new(AtomicUsize::new(0));
    if let Some((listener, metrics)) = metrics_listener.zip(metrics) {
        let connections = Arc::clone(&connections);
        let snapshot = move || {
            let (cache, sessions, tools) = (cache.stats(), sessions(), tools.stats());
            Snapshot {
                tools: ToolStats {
                    running: tools.running,
                    queued: tools.queued,
                    timeouts: tools.timeouts,
                },
                cache_bytes: cache.bytes,
                cache_items: cache.items,
                cache_idle_releases: cache.releases,
                streamable_sessions: sessions.streamable,
                sse_sessions: sessions.sse,
                connections: connections.load(Relaxed),
            }
        };
        serve_metrics(listener, metrics, snapshot, shutdown.clone())?;
    }
    let limits = Limits {
        connections: connection_limit(config),
        ..Limits::default()
    };
    let interrupted = server::serve_counted(listener, app, shutdown, limits, &connections).await;
    if interrupted > 0 {
        log::warn("requests_interrupted")
            .field("connections", interrupted)
            .emit();
    }
    Ok(())
}

async fn bind(variable: &str, address: SocketAddr) -> io::Result<TcpListener> {
    TcpListener::bind(address).await.map_err(|error| {
        let reason = format!("{variable}: cannot listen on {address}: {error}");
        io::Error::new(error.kind(), reason)
    })
}

/// Atende `/metrics` à parte, com as mesmas proteções e um teto próprio de
/// conexões, até o encerramento.
fn serve_metrics(
    listener: TcpListener,
    metrics: Arc<Metrics>,
    snapshot: impl Fn() -> Snapshot + Clone + Send + Sync + 'static,
    shutdown: Shutdown,
) -> io::Result<()> {
    let address = listener.local_addr()?;
    log::info("metrics_listening")
        .field("address", address)
        .emit();
    if !address.ip().to_canonical().is_loopback() {
        log::warn("metrics_exposed")
            .field("address", address)
            .field("reason", "metrics have no authentication")
            .emit();
    }
    let limits = Limits {
        connections: METRICS_CONNECTIONS,
        ..Limits::default()
    };
    let app = metrics::router(metrics, snapshot);
    tokio::spawn(server::serve(listener, app, shutdown, limits));
    Ok(())
}

/// Conexões que o limite de arquivos abertos do processo comporta, até
/// `WLM_CONNECTION_MAX`, com lugar para as tools e as métricas.
fn connection_limit(config: &Config) -> usize {
    let wanted = config.connection_max;
    let open_files = getrlimit(Resource::Nofile).current;
    let metrics = config
        .metrics_listen
        .map_or(0, |_| server::files_for(METRICS_CONNECTIONS));
    let tools = FILES_PER_TOOL * config.tool_max_total as u64;
    let limit = server::connections_for(wanted, open_files, tools + metrics);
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
        net::TcpStream,
        os::unix::fs::PermissionsExt,
        process::{Child, ChildStdout, Command, Stdio},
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
            Self::start_in(TempDir::new().unwrap(), variables)
        }

        /// O mesmo, com o conteúdo de `root`.
        fn start_in(root: TempDir, variables: &[(&str, &str)]) -> Self {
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

    /// Envia uma requisição e devolve a resposta inteira.
    fn exchange(address: SocketAddr, request: &str) -> String {
        let mut stream = connect(address);
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        response
    }

    fn get(address: SocketAddr, path: &str) -> String {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        exchange(address, &request)
    }

    /// Valor de uma série. A conexão que a consulta usa outra porta.
    fn metric(address: SocketAddr, series: &str) -> String {
        let page = get(address, "/metrics");
        let value = |line: &str| Some(line.strip_prefix(series)?.strip_prefix(' ')?.to_owned());
        page.lines()
            .find_map(value)
            .unwrap_or_else(|| panic!("falta {series} em\n{page}"))
    }

    /// Espera as conexões abertas chegarem a este número. O servidor só deixa de
    /// contar uma depois que o cliente fecha o lado dele (001 RF-07), logo após a
    /// resposta inteira.
    fn wait_connections(address: SocketAddr, expected: &str) {
        let limit = Instant::now() + Duration::from_secs(5);
        loop {
            let open = metric(address, "wlm_connections");
            if open == expected {
                return;
            }
            assert!(Instant::now() < limit, "{open} conexões, e não {expected}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 010 RF-18 e RF-19.
    #[test]
    fn metrics_have_their_own_address_and_follow_the_server() {
        let mut server = Server::start_with(&[
            ("WLM_METRICS_LISTEN", "127.0.0.1:0"),
            ("WLM_TOKEN", "s3cret"),
        ]);
        let address = server.wait_address();
        let event = server.wait_event("metrics_listening");
        let metrics: SocketAddr = event["address"].as_str().unwrap().parse().unwrap();

        let page = get(metrics, "/metrics");
        assert!(page.starts_with("HTTP/1.1 200 OK\r\n"), "{page}");
        assert!(page.contains("content-type: text/plain; version=0.0.4"));
        assert!(get(metrics, "/healthz").starts_with("HTTP/1.1 404"));
        assert!(get(address, "/metrics").starts_with("HTTP/1.1 404"));
        wait_connections(metrics, "0");

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Authorization: Bearer s3cret\r\nAccept: application/json, text/event-stream\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let response = exchange(address, &request);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let mut channel = connect(address);
        channel
            .write_all(b"GET /sse HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer s3cret\r\n\r\n")
            .unwrap();
        assert!(channel.read(&mut [0; 16]).unwrap() > 0);

        for (series, value) in [
            (
                r#"wlm_requests_total{method="initialize",result="success"}"#,
                "1",
            ),
            (
                r#"wlm_request_duration_seconds_count{method="initialize"}"#,
                "1",
            ),
            // `/metrics` na porta principal não existe; `/healthz` não conta.
            (
                r#"wlm_requests_total{method="other",result="refused"}"#,
                "1",
            ),
            (
                r#"wlm_requests_total{method="other",result="accepted"}"#,
                "1",
            ),
            (r#"wlm_sessions{transport="streamable-http"}"#, "1"),
            (r#"wlm_sessions{transport="http+sse"}"#, "1"),
            ("wlm_tools_running", "0"),
        ] {
            assert_eq!(metric(metrics, series), value, "{series}");
        }
        wait_connections(metrics, "1");
        assert_ne!(metric(metrics, "wlm_cache_bytes"), "0");

        // As proteções de 001 também valem aqui.
        let mut stream = connect(metrics);
        let _ = stream.write_all(format!("GET / HTTP/1.1\r\nA: {}", "a".repeat(17_000)).as_bytes());
        let mut status = [0; 12];
        stream.read_exact(&mut status).unwrap();
        assert_eq!(&status, b"HTTP/1.1 431");

        server.signal(Signal::TERM);
        assert_eq!(server.exit_code(), Some(0));
    }

    /// 006 RF-15, RF-17 e RF-18 nas métricas de 010 RF-19: o limite da
    /// configuração, a fila e o tempo esgotado chegam ao executor e voltam.
    #[test]
    fn metrics_follow_the_tools() {
        let root = TempDir::new().unwrap();
        fs::create_dir(root.path().join("tools")).unwrap();
        let tool = r#"{"description": "Waits", "command": ["sleep", "60"], "timeout": "2s"}"#;
        fs::write(root.path().join("tools/wait.json"), tool).unwrap();
        let mut server = Server::start_in(
            root,
            &[
                ("WLM_METRICS_LISTEN", "127.0.0.1:0"),
                ("WLM_TOOL_MAX_PER_IP", "1"),
            ],
        );
        let address = server.wait_address();
        let event = server.wait_event("metrics_listening");
        let metrics: SocketAddr = event["address"].as_str().unwrap().parse().unwrap();

        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"wait","_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"t","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#;
        let request = format!(
            "POST /mcp HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\
             Accept: application/json, text/event-stream\r\n\
             Content-Type: application/json\r\nMCP-Protocol-Version: 2026-07-28\r\n\
             Mcp-Method: tools/call\r\nMcp-Name: wait\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let calls: Vec<_> = (0..2)
            .map(|_| {
                let mut stream = connect(address);
                stream.write_all(request.as_bytes()).unwrap();
                stream
            })
            .collect();
        let wait_metrics = |expected: [&str; 3]| {
            let started = Instant::now();
            let series = [
                "wlm_tools_running",
                "wlm_tools_queued",
                "wlm_tool_timeouts_total",
            ];
            loop {
                let values = series.map(|series| metric(metrics, series));
                if values == expected {
                    break;
                }
                assert!(started.elapsed() < LIMIT, "{values:?}, e não {expected:?}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        wait_metrics(["1", "1", "0"]);
        for mut call in calls {
            let mut response = String::new();
            call.read_to_string(&mut response).unwrap();
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.contains(r#""isError":true"#), "{response}");
        }
        let timeouts = metric(metrics, "wlm_tool_timeouts_total");
        wait_metrics(["0", "0", &timeouts]);
        assert_ne!(timeouts, "0");
    }

    /// Conexões paradas nas métricas não ocupam o teto da porta principal.
    #[test]
    fn metrics_connections_do_not_use_the_main_limit() {
        let mut server = Server::start_with(&[
            ("WLM_METRICS_LISTEN", "0.0.0.0:0"),
            ("WLM_CONNECTION_MAX", "1"),
        ]);
        let address = server.wait_address();
        let event = server.wait_event("metrics_exposed");
        assert_eq!(event["level"], "warn");
        let port = event["address"].as_str().unwrap().rsplit_once(':').unwrap();
        let metrics = SocketAddr::from(([127, 0, 0, 1], port.1.parse().unwrap()));

        // Teto e reserva de loopback, todos ocupados.
        let _open: Vec<_> = (0..METRICS_CONNECTIONS + 8)
            .map(|_| connect(metrics))
            .collect();
        // Sem enviar nada: a recusa não espera a requisição.
        let mut response = String::new();
        connect(metrics).read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 503"), "{response}");
        health::check(address).unwrap();
    }

    #[test]
    fn metrics_address_in_use_names_the_variable() {
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let taken = taken
            .local_addr()
            .map(|it| (it.to_string(), taken))
            .unwrap();
        let mut server = Server::start_with(&[("WLM_METRICS_LISTEN", &taken.0)]);
        let event = server.wait_event("startup_failed");
        let error = event["error"].as_str().unwrap();
        assert!(error.contains("WLM_METRICS_LISTEN"), "{error}");
        assert_eq!(server.exit_code(), Some(1));
    }

    /// Vale para o servidor inteiro, e não só para quem chama.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_server_never_gets_huge_pages() {
        let mut server = Server::start("127.0.0.1:0");
        server.wait_address();
        let status = fs::read_to_string(format!("/proc/{}/status", server.process.id())).unwrap();
        let line = status.lines().find(|it| it.starts_with("THP_enabled:"));
        assert_eq!(line, Some("THP_enabled:\t0"));
    }

    /// 006 RF-14. O efeito em `/proc` é conferido na imagem.
    #[cfg(target_os = "linux")]
    #[test]
    fn process_is_hidden_from_others_of_the_same_user() {
        use rustix::process::{DumpableBehavior, dumpable_behavior};
        hide_process().unwrap();
        assert_eq!(dumpable_behavior().unwrap(), DumpableBehavior::NotDumpable);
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
