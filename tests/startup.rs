//! Falhas de inicialização, sigilo do token, checagem de saúde e prazo de
//! encerramento, com o binário real.
//!
//! verify: transport

mod common;

use std::{
    fs,
    io::Write,
    net::TcpStream,
    os::unix::fs::PermissionsExt,
    process::{Command, Output},
    time::{Duration, Instant},
};

use common::{Content, Exit, Server, client};

const SECRET: &str = "s3cret-value";

fn assert_secret_absent(exit: &Exit) {
    assert!(!format!("{exit:?}").contains(SECRET), "{exit:#?}");
}

/// Roda `healthcheck` só com as variáveis informadas.
fn healthcheck(variables: &[(&str, &str)]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_white-label-mcp"))
        .arg("healthcheck")
        .env_clear()
        .envs(variables.iter().copied())
        .output()
        .unwrap()
}

/// 001, falhas: a pasta vazia só gera aviso, e o servidor atende.
#[tokio::test]
async fn empty_folder_only_warns() {
    let server = Server::builder(Content::new()).start().await;
    let event = server.wait_event("root_empty").await;
    assert_eq!(event["level"], "warn");
    let response = client().get(server.url("/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);

    let server = Server::builder(Content::example()).start().await;
    let exit = server.stop().await;
    assert!(exit.logs.iter().all(|event| event["event"] != "root_empty"));
}

/// 001, falhas: a pasta ilegível encerra o processo, e o erro cita o caminho.
#[tokio::test]
async fn unreadable_folder_prevents_the_startup() {
    // O usuário root lê mesmo sem permissão.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let locked = Content::new();
    let permissions = |mode| fs::set_permissions(locked.path(), fs::Permissions::from_mode(mode));
    permissions(0o000).unwrap();
    let path = locked.path().to_str().unwrap();
    let builder = Server::builder(Content::new()).env("WLM_ROOT", path);
    let exit = builder.run_to_exit().await;
    // Sem a permissão de volta, a pasta não seria apagada.
    permissions(0o700).unwrap();
    assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
    let error = exit.event("startup_failed")["error"].as_str().unwrap();
    assert!(
        error.contains("WLM_ROOT") && error.contains(path),
        "{error}"
    );

    // Um arquivo no lugar da pasta também é recusado.
    let content = Content::new().file("plain", "");
    let path = content.path().join("plain").to_str().unwrap().to_owned();
    let builder = Server::builder(content).env("WLM_ROOT", &path);
    let exit = builder.run_to_exit().await;
    assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
}

/// 003 RF-11, RF-12 e RF-16: erro no token impede a inicialização, cita a
/// variável e não mostra o valor.
#[tokio::test]
async fn unusable_token_prevents_the_startup_without_showing_it() {
    let content = Content::new()
        .file("token", SECRET)
        .file("empty", "\n")
        .file("two-lines", format!("{SECRET}\n{SECRET}"))
        // 003 RF-16: cortado, ainda seria um token válido, mas outro.
        .file("long", format!("{:20}{SECRET:x<4096}", ""));
    let path = |name: &str| content.path().join(name).to_str().unwrap().to_owned();
    let spaced = format!("{SECRET} {SECRET}");
    let cases = [
        (vec![("WLM_TOKEN", spaced)], "WLM_TOKEN"),
        (
            vec![
                ("WLM_TOKEN", SECRET.to_owned()),
                ("WLM_TOKEN_FILE", path("token")),
            ],
            "WLM_TOKEN",
        ),
        (vec![("WLM_TOKEN_FILE", path("empty"))], "WLM_TOKEN_FILE"),
        (vec![("WLM_TOKEN_FILE", path("absent"))], "WLM_TOKEN_FILE"),
        (
            vec![("WLM_TOKEN_FILE", path("two-lines"))],
            "WLM_TOKEN_FILE",
        ),
        (vec![("WLM_TOKEN_FILE", path("long"))], "WLM_TOKEN_FILE"),
        // Engano comum: o próprio token no lugar do caminho.
        (
            vec![("WLM_TOKEN_FILE", SECRET.to_owned())],
            "WLM_TOKEN_FILE",
        ),
    ];
    for (variables, expected) in cases {
        let mut builder = Server::builder(Content::new());
        for (name, value) in &variables {
            builder = builder.env(name, value);
        }
        let exit = builder.run_to_exit().await;
        assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
        assert_eq!(exit.event("invalid_config")["variable"], expected);
        assert_secret_absent(&exit);
    }
}

/// 008 RF-07 e 010 RF-15: em nível `debug`, nem o token configurado nem o que o
/// cliente envia aparecem no log.
#[tokio::test]
async fn token_and_request_data_stay_out_of_the_log() {
    let server = Server::builder(Content::new())
        .env("WLM_TOKEN", SECRET)
        .start()
        .await;
    let configuration = server.wait_event("configuration").await;
    assert_eq!(configuration["global_token"], true);
    for path in ["/healthz", "/unknown"] {
        let url = server.url(&format!("{path}?token={SECRET}"));
        let request = client().get(url).bearer_auth(SECRET);
        let body = request.send().await.unwrap().text().await.unwrap();
        assert!(!body.contains(SECRET));
    }
    assert_secret_absent(&server.stop().await);
}

/// 008 RF-13 e RF-14. Sem a recusa, `::ffff:10.0.0.0/8` viraria `::/8`.
#[tokio::test]
async fn invalid_proxy_prevents_the_startup_and_is_cited() {
    for entry in ["10.0.0.0/33", "::ffff:10.0.0.0/8"] {
        let builder = Server::builder(Content::new()).env("TRUSTED_PROXIES", entry);
        let exit = builder.run_to_exit().await;
        assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
        let event = exit.event("invalid_config");
        assert_eq!(event["variable"], "TRUSTED_PROXIES");
        assert!(event["error"].as_str().unwrap().contains(entry));
    }
}

/// 003 RF-15: um cache menor que o padrão do maior arquivo basta para iniciar;
/// os dois informados e incompatíveis, não.
#[tokio::test]
async fn small_cache_needs_no_other_variable() {
    let small = || Server::builder(Content::new()).env("WLM_CACHE_MAX_BYTES", "256KiB");
    let server = small().start().await;
    let response = client().get(server.url("/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);

    let exit = small()
        .env("WLM_CACHE_MAX_FILE", "512KiB")
        .run_to_exit()
        .await;
    assert_eq!(exit.status.code(), Some(1), "{exit:#?}");
    let event = exit.event("invalid_config");
    assert_eq!(event["variable"], "WLM_CACHE_MAX_FILE");
}

/// 009 RF-07: o resultado do subcomando segue o estado do servidor.
#[tokio::test]
async fn healthcheck_follows_the_state_of_the_server() {
    let server = Server::builder(Content::new()).start().await;
    let address = server.address.to_string();
    // Mantém a porta ocupada depois do fim do servidor. Sem isso, o de outro
    // teste poderia recebê-la e responder no lugar dele.
    let _held = TcpStream::connect(server.address).unwrap();
    let result = healthcheck(&[("WLM_LISTEN", &address)]);
    assert!(result.status.success(), "{result:?}");

    server.stop().await;
    let result = healthcheck(&[("WLM_LISTEN", &address), ("WLM_TOKEN", SECRET)]);
    assert_eq!(result.status.code(), Some(1), "{result:?}");
    assert!(!format!("{result:?}").contains(SECRET));

    let result = healthcheck(&[("WLM_LISTEN", "nowhere")]);
    assert_eq!(result.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&result.stderr).contains("WLM_LISTEN"));
}

/// 001, encerramento: uma conexão sem os cabeçalhos completos é fechada na hora
/// e não segura o processo.
#[tokio::test]
async fn unfinished_request_does_not_delay_the_exit() {
    let server = Server::builder(Content::new()).start().await;
    let mut stream = TcpStream::connect(server.address).unwrap();
    stream
        .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nX: ")
        .unwrap();
    // Garante que o servidor já aceitou a conexão acima.
    let response = client().get(server.url("/healthz")).send().await.unwrap();
    assert_eq!(response.status(), 200);

    let started = Instant::now();
    let exit = server.stop().await;
    assert!(started.elapsed() < Duration::from_secs(3), "{exit:#?}");
    assert_eq!(exit.status.code(), Some(0), "{exit:#?}");
    assert_eq!(exit.logs.last().unwrap()["event"], "stopped");
}
