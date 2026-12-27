//! Testes com processos de verdade. Todos passam por [`Tools`]: o supervisor
//! encerraria um filho criado por outro caminho.

use std::{fs, path::PathBuf};

use rustix::process::{Pid, test_kill_process};
use serde_json::{Value, json};
use tokio::{sync::OwnedSemaphorePermit, time::sleep};

use super::{family::processes, *};
use crate::{
    cache::CacheSource,
    content::{
        site::testing::{TestFolder, config},
        source::{ActiveServer, ContentSource, ServerHandle},
    },
};

const CLIENT: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
/// Folga para uma máquina ocupada.
const PATIENCE: Duration = Duration::from_secs(10);

/// Um limitador só com o teto do container, sem teto na fila.
struct Gate(Arc<Semaphore>);

impl Slots for Gate {
    type Permit = OwnedSemaphorePermit;

    async fn acquire(&self, ip: IpAddr, wait: Duration) -> Result<Self::Permit, Busy> {
        assert_eq!(ip, CLIENT);
        if self.0.is_closed() {
            return Err(Busy::QueueFull);
        }
        let turn = timeout(wait, Arc::clone(&self.0).acquire_owned()).await;
        turn.map_err(|_| Busy::TimedOut)?
            .map_err(|_| Busy::QueueFull)
    }
}

fn environment() -> Vec<(OsString, OsString)> {
    [
        ("WLM_TOKEN", "s3cret"),
        ("OTHER_TOKEN", "s3cret"),
        ("API_URL", "http://api"),
        ("PATH", "/evil"),
    ]
    .map(|(name, value)| (name.into(), value.into()))
    .into()
}

struct Rig {
    folder: TestFolder,
    source: CacheSource,
    slots: Arc<Semaphore>,
    tools: Tools<Gate>,
}

impl Rig {
    fn new(files: &[(&str, &str)]) -> Self {
        Self::with(files, &[("WLM_MODE", "single")])
    }

    fn with(files: &[(&str, &str)], variables: &[(&str, &str)]) -> Self {
        let folder = TestFolder::with(files, variables);
        let source = CacheSource::new(&config(folder.path(), variables)).unwrap();
        let slots = Arc::new(Semaphore::new(100));
        let tools = Tools::with_environment(Gate(Arc::clone(&slots)), environment);
        Self {
            folder,
            source,
            slots,
            tools,
        }
    }

    /// Uma tool `t` que roda um script, com os parâmetros `a` e `b` em `$1` e
    /// `$2`.
    fn script(script: &str, fields: &str) -> Self {
        let tool = format!(
            "command: [sh, -c, {}, sh, '{{{{a}}}}', '{{{{b}}}}']\n\
             params: {{a: {{type: string}}, b: {{type: array, items: string}}}}\n{fields}",
            json!(script)
        );
        Self::new(&[("tools/t.yaml", &tool)])
    }

    async fn call(
        &self,
        server: Option<&str>,
        arguments: &Value,
    ) -> Result<ToolOutput, ToolFailed> {
        let active = self.source.open(server).await.unwrap().enter();
        let tool = active.tool("t").await.unwrap();
        let Action::Command(command) = tool.action() else {
            panic!("not a command");
        };
        let call = ToolCall {
            tool: &tool,
            command,
            arguments: &arguments.to_string(),
        };
        self.tools.runner(CLIENT).run(&active, call).await
    }

    async fn run(&self, arguments: Value) -> ToolOutput {
        self.call(None, &arguments).await.unwrap()
    }

    fn file(&self, name: &str) -> PathBuf {
        self.folder.path().join(name)
    }

    /// Números que os processos escreveram em `pids`, quando houver `count`.
    async fn pids(&self, count: usize) -> Vec<Pid> {
        let file = self.file("pids");
        let work = spawn_blocking(move || {
            let started = std::time::Instant::now();
            loop {
                let text = fs::read_to_string(&file).unwrap_or_default();
                let pids: Vec<_> = text.lines().map(|it| it.trim().parse().unwrap()).collect();
                if pids.len() >= count {
                    return pids.into_iter().filter_map(Pid::from_raw).collect();
                }
                assert!(started.elapsed() < PATIENCE, "{text:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        work.await.unwrap()
    }

    /// Roda uma tool que não termina sozinha até o tempo limite, que só vence
    /// depois de haver `count` números em `pids`. Com o tempo de verdade, em uma
    /// máquina ocupada, ele venceria antes de os processos existirem.
    async fn expire(&self, count: usize) -> (ToolOutput, Vec<Pid>) {
        // Parado, o relógio só salta para o próximo prazo quando não há mais nada
        // a fazer, e a thread de `pids` conta como algo a fazer.
        tokio::time::pause();
        let arguments = json!({});
        let (output, pids) = tokio::join!(self.call(None, &arguments), self.pids(count));
        tokio::time::resume();
        (output.unwrap(), pids)
    }

    /// Espera todas as vagas voltarem.
    async fn idle(&self) {
        let started = Instant::now();
        while self.slots.available_permits() < 100 {
            assert!(started.elapsed() < PATIENCE, "a vaga não foi liberada");
            sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(self.tools.stats().running, 0);
    }
}

/// Espera o processo sumir, já recolhido.
async fn gone(pid: Pid) {
    let started = Instant::now();
    while test_kill_process(pid).is_ok() {
        assert!(started.elapsed() < PATIENCE, "{pid:?} continua vivo");
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn arguments_arrive_intact() {
    let rig = Rig::script(r#"printf '%s:' "$#"; printf '<%s>' "$@""#, "");
    let odd = "; echo $(id) `id` 'a' \"b\" \\ | & > x  *\nline é";
    let output = rig
        .run(json!({ "a": odd, "b": [odd, "", "two words"] }))
        .await;
    let expected = format!("4:<{odd}><{odd}><><two words>");
    assert_eq!(output, ToolOutput::success(expected));
    assert_eq!(rig.run(json!({})).await, ToolOutput::success("0:<>"));

    // Grande o bastante para ser conferido em outra thread.
    let large = "é\n".repeat(20_000);
    let output = rig.run(json!({ "a": large })).await;
    assert_eq!(output, ToolOutput::success(format!("1:<{large}>")));
    for arguments in [json!({ "a": 1 }), json!({ "a": 1, "b": [large] })] {
        let output = rig.run(arguments).await;
        let expected = "Invalid arguments: a: must be of type string";
        assert_eq!(output, ToolOutput::error(expected));
    }
}

#[tokio::test]
async fn arguments_beyond_the_limits_are_refused() {
    let rig = Rig::script("true", "");
    let refused = async |lengths: &[usize], start: &str| {
        let texts: Vec<_> = lengths.iter().map(|it| "a".repeat(*it)).collect();
        let output = rig.run(json!({ "b": texts })).await;
        assert!(output.is_error);
        assert!(output.text.starts_with(start), "{output:?}");
        assert!(output.text.contains(arguments::TOO_LONG), "{output:?}");
    };
    refused(&[700_000, 400_000], "Invalid arguments").await;
    if cfg!(target_os = "linux") {
        // 128 KiB por argumento: só o sistema recusa.
        refused(&[200_000], "The command could not be started").await;
    }
    rig.idle().await;
}

#[tokio::test]
async fn failures_show_the_code_and_both_outputs() {
    let rig = Rig::script("echo out; echo err >&2; exit 3", "");
    let expected = "Exit code: 3\n\nstdout:\nout\n\nstderr:\nerr";
    assert_eq!(rig.run(json!({})).await, ToolOutput::error(expected));
    let rig = Rig::script("echo out; kill -9 $$", "");
    let expected = "The command was terminated by signal 9.\n\nstdout:\nout";
    assert_eq!(rig.run(json!({})).await, ToolOutput::error(expected));
    let rig = Rig::script(r"printf 'a\377b'; echo err >&2", "");
    assert_eq!(rig.run(json!({})).await, ToolOutput::success("a\u{FFFD}b"));
}

#[tokio::test]
async fn programs_that_cannot_start_are_explained() {
    for (program, reason) in [
        ("no-such-program", "not found"),
        ("./absent.sh", "not found"),
        ("./plain.txt", "cannot be executed"),
        ("./out.sh", "cannot be executed"),
        ("/etc", "cannot be executed"),
    ] {
        let rig = Rig::new(&[
            ("tools/t.yaml", &format!("command: [{program}]")),
            ("plain.txt", "echo"),
        ]);
        rig.folder.link("/bin/sh", "out.sh");
        let output = rig.run(json!({})).await;
        assert!(output.is_error);
        assert!(output.text.contains(reason), "{program}: {output:?}");
        rig.idle().await;
    }
}

#[tokio::test]
async fn relative_program_runs_in_the_server_folder() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::new(&[
        ("tools/t.yaml", "command: [./bin/x.sh]"),
        ("bin/x.sh", "#!/bin/sh\npwd -P; cat; echo end"),
    ]);
    fs::set_permissions(rig.file("bin/x.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    let root = rig.folder.path().canonicalize().unwrap();
    // `cat` termina na hora: a entrada está no fim.
    let expected = format!("{}\nend\n", root.display());
    assert_eq!(rig.run(json!({})).await, ToolOutput::success(expected));
}

/// RF-09: um link pode levar a outro ponto da pasta montada, mas não para fora.
#[tokio::test]
async fn program_may_be_shared_by_the_servers_of_the_folder() {
    use std::os::unix::fs::PermissionsExt;

    let rig = Rig::with(
        &[
            ("one/tools/t.yaml", "command: [./bin/x.sh]"),
            ("shared/x.sh", "#!/bin/sh\necho shared"),
        ],
        &[("WLM_MODE", "multi")],
    );
    fs::set_permissions(rig.file("shared/x.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(rig.file("one/bin")).unwrap();
    rig.folder.link("../../shared/x.sh", "one/bin/x.sh");
    let output = rig.call(Some("one"), &json!({})).await;
    assert_eq!(output, Ok(ToolOutput::success("shared\n")));

    fs::remove_file(rig.file("one/bin/x.sh")).unwrap();
    rig.folder.link("/bin/sh", "one/bin/x.sh");
    let output = rig.call(Some("one"), &json!({})).await.unwrap();
    assert!(output.is_error);
    assert!(output.text.contains("cannot be executed"), "{output:?}");
}

#[tokio::test]
async fn no_environment_exposes_a_token() {
    let tool = |env: &str| format!("command: [env]\nenv: {env}");
    let list = "[API_URL, WLM_TOKEN, OTHER_TOKEN, WLM_TOKEN_FILE, PATH]";
    for (env, has_url) in [("none", false), ("all", true), (list, true)] {
        let rig = Rig::with(
            &[
                ("one/tools/t.yaml", &tool(env)),
                // O token é de outro servidor MCP.
                ("two/server.yaml", "token: {env: OTHER_TOKEN}"),
                ("two/tools.yaml", "tools: []"),
            ],
            &[("WLM_MODE", "multi")],
        );
        let output = rig.call(Some("one"), &json!({})).await.unwrap();
        assert!(!output.is_error);
        assert!(output.text.contains("PATH=/usr/local/sbin:"), "{output:?}");
        assert!(!output.text.contains("s3cret"), "{env}: {output:?}");
        assert!(!output.text.contains("evil"), "{env}: {output:?}");
        assert_eq!(output.text.contains("API_URL=http://api"), has_url, "{env}");

        // Sem saber qual é a variável, nada pode ser herdado.
        rig.folder.write("two/server.yaml", "token: {");
        let source = CacheSource::new(&config(rig.folder.path(), &[("WLM_MODE", "multi")]));
        let rig = Rig {
            source: source.unwrap(),
            ..rig
        };
        let result = rig.call(Some("one"), &json!({})).await;
        assert_eq!(result.is_err(), env != "none", "{env}");
    }
}

#[tokio::test]
async fn output_above_the_limit_is_cut_and_reported() {
    let limits = ("server.yaml", "limits: {toolMaxOutput: 1KiB}");
    let script = "i=0; while [ $i -lt 5000 ]; do echo 0123456789é; i=$((i+1)); done; \
                  echo done > finished";
    let tool = format!("command: [sh, -c, {}]", json!(script));
    let rig = Rig::new(&[("tools/t.yaml", &tool), limits]);
    let output = rig.run(json!({})).await;
    assert!(!output.is_error);
    let (text, notice) = output.text.split_at(output.text.len() - 33);
    assert_eq!(notice, "\n[output truncated at 1024 bytes]");
    assert!((1020..=1024).contains(&text.len()), "{}", text.len());
    assert!(text.starts_with("0123456789é\n0123456789é\n"));
    // O processo seguiu até o fim.
    assert_eq!(fs::read_to_string(rig.file("finished")).unwrap(), "done\n");
}

#[tokio::test]
async fn time_limit_ends_every_process() {
    // O líder sai, um filho segura a saída, e outro ignora o SIGTERM.
    let script = "echo partial
        (echo $(exec sh -c 'echo $PPID') >> pids; sleep 60) &
        (trap '' TERM; exec sh -c 'echo $$ >> pids; trap \"\" TERM; while :; do sleep 1; done') &
        echo $$ >> pids";
    let rig = Rig::script(script, "timeout: 500ms");
    let (output, pids) = rig.expire(3).await;
    let expired = Instant::now();
    let expected = "The command timed out after 500ms.\n\nstdout:\npartial";
    assert_eq!(output, ToolOutput::error(expected));
    // A resposta não espera, e a vaga só volta depois do SIGKILL.
    assert_eq!(rig.tools.stats().running, 1);
    for pid in pids {
        gone(pid).await;
    }
    rig.idle().await;
    assert!(expired.elapsed() >= Duration::from_millis(1900));
    assert_eq!(rig.tools.stats().timeouts, 1);
}

#[tokio::test]
async fn dropping_the_call_ends_every_process() {
    let script = "sleep 60 & echo $! >> pids; echo $$ >> pids; wait";
    let rig = Rig::script(script, "");
    let arguments = json!({});
    let pids = tokio::select! {
        _ = rig.call(None, &arguments) => panic!("the tool ended"),
        pids = rig.pids(2) => pids,
    };
    for pid in pids {
        gone(pid).await;
    }
    rig.idle().await;
    // Em qualquer ponto da criação, nada fica para trás.
    for step in 0..60 {
        let call = rig.call(None, &arguments);
        let _ = timeout(Duration::from_micros(step * 100), call).await;
    }
    rig.idle().await;
    let text = fs::read_to_string(rig.file("pids")).unwrap();
    for pid in text
        .lines()
        .filter_map(|it| Pid::from_raw(it.parse().unwrap()))
    {
        gone(pid).await;
    }
}

#[tokio::test]
async fn what_a_finished_tool_leaves_is_ended() {
    let script = "sleep 60 > /dev/null 2>&1 & echo $! >> pids; echo end";
    let rig = Rig::script(script, "");
    let started = Instant::now();
    assert_eq!(rig.run(json!({})).await, ToolOutput::success("end\n"));
    assert!(started.elapsed() < Duration::from_secs(5));
    gone(rig.pids(1).await[0]).await;
}

#[tokio::test]
async fn a_tool_may_close_its_output_and_go_on() {
    let rig = Rig::script("exec > /dev/null 2>&1; sleep 0.2; exit 4", "");
    assert_eq!(rig.run(json!({})).await, ToolOutput::error("Exit code: 4"));
}

#[tokio::test]
async fn slots_are_respected() {
    // O relógio só anda quando não há mais nada a fazer: ver [`Rig::expire`].
    tokio::time::pause();
    let rig = Rig::script("sleep 0.3; echo end", "timeout: 100ms");
    let all = Arc::clone(&rig.slots)
        .acquire_many_owned(100)
        .await
        .unwrap();
    let arguments = json!({});
    let (output, ()) = tokio::join!(rig.call(None, &arguments), async {
        while rig.tools.stats().queued == 0 {
            sleep(Duration::from_millis(1)).await;
        }
        assert_eq!(rig.tools.stats().running, 0);
    });
    let expected = ToolOutput::error(Busy::TimedOut.to_string());
    assert_eq!(output, Ok(expected));
    // Um argumento inválido não espera a vez.
    let output = rig.run(json!({ "x": 1 })).await;
    assert!(output.text.starts_with("Invalid arguments"));
    // O tempo na fila não conta no de execução.
    let rig = Rig::script("sleep 0.3; echo end", "timeout: 60s");
    let one = Arc::clone(&rig.slots)
        .acquire_many_owned(100)
        .await
        .unwrap();
    let (output, ()) = tokio::join!(rig.call(None, &arguments), async {
        sleep(Duration::from_millis(59_900)).await;
        tokio::time::resume();
        drop(one);
    });
    assert_eq!(output, Ok(ToolOutput::success("end\n")));
    rig.idle().await;
    drop(all);
    rig.slots.close();
    let output = rig.run(json!({})).await;
    assert_eq!(output, ToolOutput::error(Busy::QueueFull.to_string()));
    let stats = rig.tools.stats();
    assert_eq!((stats.queued, stats.running, stats.refusals), (0, 0, 1));
}

/// Várias tools ao mesmo tempo, com órfãos: cada uma recebe o próprio código, e
/// nenhuma herda arquivos ou sinais do servidor ou das outras.
#[tokio::test]
async fn concurrent_tools_do_not_mix() {
    let script = r#"(sleep 0.05 > /dev/null 2>&1 &) ; (true &)
        [ -d /proc/self/fd ] && ls /proc/self/fd | wc -l && grep -E 'Sig(Blk|Ign)' /proc/self/status
        exit $1"#;
    let rig = Rig::script(script, "");
    let codes = 1..=100;
    let calls = codes.map(|code| {
        let rig = &rig;
        async move {
            let output = rig.run(json!({ "a": code.to_string() })).await;
            let first = output.text.lines().next().unwrap();
            assert_eq!(first, format!("Exit code: {code}"));
            if cfg!(target_os = "linux") {
                // As três saídas padrão e a pasta que o `ls` abriu.
                let zeros = "0".repeat(16);
                let expected = format!("4\nSigBlk:\t{zeros}\nSigIgn:\t{zeros}");
                assert!(output.text.ends_with(&expected), "{output:?}");
            }
        }
    });
    let mut calls: Vec<_> = calls.map(Box::pin).collect();
    std::future::poll_fn(|context| {
        calls.retain_mut(|call| call.as_mut().poll(context).is_pending());
        if calls.is_empty() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    rig.idle().await;
}

#[tokio::test]
async fn only_the_standard_descriptors_reach_a_tool() {
    let script = "for fd in 0 1 2 3 4 5 6 7 8 9; do [ -e /dev/fd/$fd ] && echo $fd; done; true";
    let rig = Rig::script(script, "");
    let output = rig.run(json!({})).await;
    assert_eq!(output, ToolOutput::success("0\n1\n2\n"));
}

/// Quem inicia o servidor pode deixar arquivos abertos para ele. O teste acima
/// roda de novo em um processo assim: neste, um arquivo sem `CLOEXEC` chegaria
/// às tools dos outros testes. O processo é ele mesmo uma tool, porque o
/// supervisor encerraria outro filho.
#[tokio::test]
async fn inherited_descriptors_do_not_reach_a_tool() {
    let script = r#"exec 7< /dev/null 8< /dev/null
        exec "$1" --exact tools::tests::only_the_standard_descriptors_reach_a_tool"#;
    let rig = Rig::script(script, "");
    let program = std::env::current_exe().unwrap();
    let output = rig.run(json!({ "a": program })).await;
    assert!(!output.is_error, "{output:?}");
    assert!(output.text.contains("1 passed"), "{output:?}");
}

/// Só no Linux: quem sai do grupo é achado por `/proc`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn processes_that_leave_the_group_are_ended() {
    // Um continua ligado à tool, e o outro já é órfão quando o tempo acaba.
    let script = "setsid sh -c 'echo $$ >> pids; sleep 60' &
        (setsid sh -c 'echo $$ >> pids; sleep 60' &)
        sleep 60";
    let ended = async |rig: &Rig, pids: Vec<Pid>| {
        for pid in pids {
            gone(pid).await;
        }
        rig.idle().await;
    };
    let rig = Rig::script(script, "timeout: 500ms");
    let (output, pids) = rig.expire(2).await;
    assert!(output.text.contains("timed out"), "{output:?}");
    ended(&rig, pids).await;

    let rig = Rig::script(script, "");
    let arguments = json!({});
    let pids = tokio::select! {
        _ = rig.call(None, &arguments) => panic!("the tool ended"),
        pids = async {
            // Passa por uma varredura.
            rig.pids(2).await;
            sleep(Duration::from_millis(1200)).await;
            rig.pids(2).await
        } => pids,
    };
    ended(&rig, pids).await;
}

#[cfg(target_os = "linux")]
fn is_running(pid: Pid) -> bool {
    let mut processes = processes().unwrap().into_iter();
    processes.any(|it| it.member.pid == pid && it.is_alive)
}

/// Roda `test` com outra tool em andamento do começo ao fim.
#[cfg(target_os = "linux")]
async fn beside_a_long_tool(test: impl Future<Output = ()>) {
    let long = Rig::script("echo $$ >> pids; exec sleep 600", "timeout: 1h");
    let arguments = json!({});
    tokio::select! {
        _ = long.call(None, &arguments) => panic!("the long tool ended"),
        () = async {
            long.pids(1).await;
            test.await;
            assert!(is_running(long.pids(1).await[0]));
        } => {}
    }
    long.idle().await;
}

/// RF-15: o que saiu do grupo ocupa a vaga da tool que o criou e termina com ela,
/// mesmo com outra em andamento.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn detached_processes_belong_to_the_tool_that_created_them() {
    // Ignora o SIGTERM, para que dê tempo de ver a vaga ocupada.
    let stray = "sh -c 'trap \"\" TERM; echo $$ >> pids; while :; do sleep 1; done' \
                 > /dev/null 2>&1";
    let ways = [
        // Filho da tool até ela terminar.
        format!("setsid {stray} &"),
        // Já órfão.
        format!("(setsid {stray} &)"),
        // Sem nada do ambiente da tool.
        format!("(env -i setsid {stray} &)"),
    ];
    beside_a_long_tool(async {
        for way in &ways {
            // Por tempo esgotado.
            let rig = Rig::script(&format!("{way}\nsleep 60; wait"), "timeout: 500ms");
            let (output, pids) = rig.expire(1).await;
            assert!(output.text.contains("timed out"), "{output:?}");
            assert!(is_running(pids[0]), "{way}");
            assert_eq!(rig.tools.stats().running, 1, "{way}");
            rig.idle().await;
            assert!(!is_running(pids[0]), "{way}");

            // Por cancelamento.
            let rig = Rig::script(&format!("{way}\nsleep 60; wait"), "");
            let arguments = json!({});
            let pids = tokio::select! {
                _ = rig.call(None, &arguments) => panic!("the tool ended"),
                pids = rig.pids(1) => pids,
            };
            assert_eq!(rig.tools.stats().running, 1, "{way}");
            rig.idle().await;
            assert!(!is_running(pids[0]), "{way}");

            // No fim normal, na hora.
            let script = format!("{way}\nuntil [ -s pids ]; do sleep 0.01; done; echo end");
            let rig = Rig::script(&script, "");
            assert_eq!(rig.run(json!({})).await, ToolOutput::success("end\n"));
            rig.idle().await;
            assert!(!is_running(rig.pids(1).await[0]), "{way}");
        }
    })
    .await;
}

/// Um órfão cuja tool não se conhece não espera nenhuma terminar.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn orphans_without_a_mark_are_ended() {
    use rustix::process::{Resource, Rlimit, prlimit};

    let script = "(setsid sh -c 'echo $$ >> pids; exec sleep 60' &) ; sleep 60";
    beside_a_long_tool(async {
        let rig = Rig::script(script, "");
        let arguments = json!({});
        tokio::select! {
            _ = rig.call(None, &arguments) => panic!("the tool ended"),
            () = async {
                let pid = rig.pids(1).await[0];
                // Com a marca, sobrevive às varreduras.
                sleep(Duration::from_millis(2200)).await;
                assert!(is_running(pid));
                let none = Rlimit { current: None, maximum: None };
                prlimit(Some(pid), Resource::Rttime, none).unwrap();
                gone(pid).await;
            } => {}
        }
        rig.idle().await;
    })
    .await;
}

/// RF-22, também para um neto que saiu do grupo.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn tools_are_the_first_to_go_without_memory() {
    // O servidor grava o valor logo depois de o programa começar.
    let script = "until [ $(cat /proc/$$/oom_score_adj) = 1000 ]; do sleep 0.01; done
        (setsid cat /proc/self/oom_score_adj)";
    let rig = Rig::script(script, "timeout: 10s");
    assert_eq!(rig.run(json!({})).await, ToolOutput::success("1000\n"));
}

/// RF-22: um filho criado antes de o servidor gravar o valor nasce sem ele. Aqui,
/// ele o apaga.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn children_born_too_early_are_also_the_first_to_go() {
    // Cada processo é alcançado uma vez. Se a varredura passar antes de ele
    // apagar o valor, vale o seguinte.
    let script = r#"attempt() {
            read -r pid rest < /proc/self/stat
            echo 0 > /proc/$pid/oom_score_adj
            [ "$(cat /proc/$pid/oom_score_adj)" = 0 ] || exit 2
            for i in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do
                [ "$(cat /proc/$pid/oom_score_adj)" = 1000 ] && exit 0
                sleep 0.1
            done
            exit 1
        }
        for i in 1 2 3 4; do (attempt) && echo found && exit; done"#;
    let rig = Rig::script(script, "timeout: 30s");
    assert_eq!(rig.run(json!({})).await, ToolOutput::success("found\n"));
}

/// Os órfãos que terminam são recolhidos, mesmo durante uma tool longa.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn orphans_do_not_become_zombies() {
    let script = "i=0; while [ $i -lt 30 ]; do (sh -c 'echo $$ >> pids' &); i=$((i+1)); done; \
                  sleep 60";
    let rig = Rig::script(script, "");
    let arguments = json!({});
    tokio::select! {
        _ = rig.call(None, &arguments) => panic!("the tool ended"),
        pids = rig.pids(30) => for pid in pids { gone(pid).await },
    }
    rig.idle().await;
}

/// Uma tool que escreve sem parar não atrasa o atendimento.
#[tokio::test]
async fn flooding_does_not_hold_the_server() {
    // A cada 64 KiB, uma pausa de 1 ms: dura mais do que a medida abaixo.
    let rig = Rig::script("head -c 60000000 /dev/zero", "timeout: 60s");
    let arguments = json!({});
    let (output, worst) = tokio::join!(rig.call(None, &arguments), async {
        let mut worst = Duration::ZERO;
        for _ in 0..400 {
            let started = Instant::now();
            sleep(Duration::from_millis(1)).await;
            worst = worst.max(started.elapsed());
        }
        worst
    });
    assert!(output.unwrap().text.contains("truncated"));
    // Folga para máquinas ocupadas: o normal é bem menos.
    assert!(worst < Duration::from_millis(200), "{worst:?}");
}

const CHILD: &str = "WLM_TEST_CLOSE";

/// Não é um teste: roda em outro processo, criado como tool pelo teste abaixo,
/// porque o encerramento vale para o processo inteiro.
#[tokio::test]
async fn closing_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let script = "trap '' TERM; echo $$ >> pids; (trap '' TERM; echo $1 >&2; sleep 60) & wait; \
                  while :; do sleep 1; done";
    let rig = Rig::script(script, "");
    let arguments = json!({ "a": "s3cret" });
    let limit = Duration::from_secs(1);
    let (pids, elapsed) = tokio::select! {
        _ = rig.call(None, &arguments) => panic!("the tool ended"),
        found = async {
            let pids = rig.pids(1).await;
            // Bloqueia, como no fim do servidor.
            let started = Instant::now();
            close(limit);
            let elapsed = started.elapsed();
            println!("closed in {} ms", elapsed.as_millis());
            (pids, elapsed)
        } => found,
    };
    if elapsed >= limit {
        // O prazo acabou antes: a máquina está ocupada, e o SIGKILL já saiu.
        gone(pids[0]).await;
    }
    assert!(test_kill_process(pids[0]).is_err());
    let left = processes().unwrap_or_default();
    let own = rustix::process::getpid().as_raw_pid();
    assert!(left.iter().all(|it| it.parent != own), "{left:?}");
    let output = rig.run(json!({})).await;
    assert_eq!(output.text, "The server cannot start commands now.");
    assert!(log::flush(PATIENCE));
}

#[tokio::test]
async fn closing_ends_everything_in_time() {
    fn with_child() -> Vec<(OsString, OsString)> {
        let mut variables: Vec<_> = std::env::vars_os().collect();
        variables.push((CHILD.into(), "1".into()));
        variables
    }

    let program = std::env::current_exe().unwrap();
    let tool = format!(
        "command: [{}, --exact, 'tools::tests::closing_child', --nocapture]\nenv: all",
        json!(program)
    );
    let mut rig = Rig::new(&[("tools/t.yaml", &tool)]);
    rig.tools = Tools::with_environment(Gate(Arc::clone(&rig.slots)), with_child);
    let output = rig.run(json!({})).await;
    assert!(!output.is_error, "{}", output.text);
    let text = &output.text;
    let (_, time) = text.split_once("closed in ").unwrap();
    let time: u64 = time.split(' ').next().unwrap().parse().unwrap();
    assert!((800..1100).contains(&time), "{time}");

    // O evento da chamada interrompida, sem o parâmetro nem a saída.
    let mut events = text.lines().filter_map(|line| {
        let start = line.find('{')?;
        serde_json::from_str::<Value>(&line[start..]).ok()
    });
    let event = events.find(|it| it["event"] == "tool").unwrap();
    assert_eq!(event["tool"], "t");
    assert_eq!(event["result"], "cancelled");
    assert_eq!(event["code"], Value::Null);
    assert!(event["duration_ms"].is_u64() && event["bytes"].is_u64());
    assert!(!text.contains("s3cret"), "{text}");
}
