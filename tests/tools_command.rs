//! Montagem do comando e resultado das tools (006 RF-02 a RF-09, RF-16 e RF-19 a
//! RF-21), em todas as versões.

#[macro_use]
mod common;

use common::{
    Content, Mode, Server,
    mcp::{Client, INVALID_PARAMS, Session, message},
    tools::{self, fail, no_children, output, refuse, succeed},
};
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        text_arrives_intact_as_one_argument,
        elements_are_built_from_the_parameters,
        values_become_text,
        invalid_arguments_are_explained_to_the_agent,
        malformed_calls_are_protocol_errors,
        result_reports_the_exit_code,
        output_that_is_not_utf_8_is_replaced,
        output_is_cut_at_the_limit,
        relative_program_starts_at_the_server_root,
        program_never_leaves_the_folder,
        batch_calls_tools_in_order,
    ]
    once: [
        huge_argument_does_not_break_the_server,
        server_file_changes_the_output_limit,
    ]
}

/// Mostra cada argumento entre `<` e `>`.
const SHOW: &str = "#!/bin/sh\nfor argument; do printf '<%s>' \"$argument\"; done\n";

fn tool(name: &str, declaration: &Value) -> Content {
    tools::content()
        .script("bin/show.sh", SHOW)
        .file(&format!("tools/{name}.json"), declaration.to_string())
}

/// Tool `show`, com `arguments` depois do comando.
fn show(arguments: &[&str], params: &Value) -> Content {
    let command: Vec<_> = ["sh", "bin/show.sh"].iter().chain(arguments).collect();
    tool("show", &json!({"command": command, "params": params}))
}

fn modern(server: &Server) -> Client {
    Client::Modern(server.mcp())
}

/// RF-04 e primeiro critério de aceite.
async fn text_arrives_intact_as_one_argument(mode: Mode) {
    let params = json!({"text": {"type": "string", "required": true}});
    let content = show(&["{{text}}", "after"], &params);
    let server = mode.builder(content).start().await;
    let texts = [
        "",
        " ",
        "two  words ",
        "a;id",
        "a && id | cat > .ran & #",
        "$(touch .ran) `touch .ran` $HOME ${HOME}",
        "\"double\" 'single' \\ \\n",
        "line\nother\r\n\ttab\n",
        "* ? [a-z] ~ {a,b} !!",
        "%s %d %%",
        "{{text}} {{script}}",
        "Olá, 世界 🚀 e\u{301}",
        "\u{1b}[31m\u{7f}",
    ];
    for mut client in Client::every(&server.mcp()).await {
        for text in texts {
            let shown = succeed(&mut client, "show", json!({"text": text})).await;
            assert_eq!(shown, format!("<{text}><after>"), "{}", client.version());
        }
    }
    assert!(!server.content().has(".ran"));
}

/// RF-02, RF-05 e RF-06.
async fn elements_are_built_from_the_parameters(mode: Mode) {
    let string = json!({"type": "string"});
    let params = json!({
        "a": string,
        "b": string,
        "list": {"type": "array", "items": "string"},
        "word": {"type": "string", "default": "d e"},
        "number": {"type": "integer", "default": 3},
        "words": {"type": "array", "items": "string", "default": ["x", "y z"]},
    });
    let elements = [
        "--a={{a}}",
        "{{a}}{{b}}",
        "{{b}}",
        "{{ a }}",
        "{{list}}",
        "{{word}}",
        "n{{number}}",
        "{{words}}",
        "end",
    ];
    let server = mode.builder(show(&elements, &params)).start().await;
    let mut client = modern(&server);
    let defaults = "<d e><n3><x><y z><end>";
    for (arguments, expected) in [
        // Basta faltar um dos parâmetros para o elemento sair.
        (json!({}), format!("<{{{{ a }}}}>{defaults}")),
        (json!({"a": "1"}), format!("<--a=1><{{{{ a }}}}>{defaults}")),
        // O texto de um valor não é procurado de novo.
        (
            json!({"a": "{{b}}", "b": "B"}),
            format!("<--a={{{{b}}}}><{{{{b}}}}B><B><{{{{ a }}}}>{defaults}"),
        ),
        // Vazio não é ausente.
        (json!({"b": ""}), format!("<><{{{{ a }}}}>{defaults}")),
        (json!({"list": []}), format!("<{{{{ a }}}}>{defaults}")),
        (
            json!({"list": ["one two", "", "$(id)", "a\nb"]}),
            format!("<{{{{ a }}}}><one two><><$(id)><a\nb>{defaults}"),
        ),
        (
            json!({"word": "w", "number": 7, "words": []}),
            "<{{ a }}><w><n7><end>".to_owned(),
        ),
    ] {
        let shown = succeed(&mut client, "show", arguments.clone()).await;
        assert_eq!(shown, expected, "{arguments}");
    }
}

async fn values_become_text(mode: Mode) {
    let params = json!({
        "integer": {"type": "integer"},
        "number": {"type": "number"},
        "boolean": {"type": "boolean"},
        "integers": {"type": "array", "items": "integer"},
        "dash": {"type": "string", "allowLeadingDash": true},
        "dashes": {"type": "array", "items": "string", "allowLeadingDash": true},
    });
    let names = params.as_object().unwrap().keys();
    let elements: Vec<_> = names.map(|name| format!("{{{{{name}}}}}")).collect();
    let elements: Vec<_> = elements.iter().map(String::as_str).collect();
    let server = mode.builder(show(&elements, &params)).start().await;
    let mut client = modern(&server);
    for (arguments, expected) in [
        (json!({"integer": 0}), "<0>"),
        // RF-08 trata de texto: um número negativo é aceito.
        (json!({"integer": -5}), "<-5>"),
        // Além da precisão de um `double`.
        (
            json!({"integer": 9_007_199_254_740_993_i64}),
            "<9007199254740993>",
        ),
        (json!({"number": 1.5}), "<1.5>"),
        (json!({"number": 2}), "<2>"),
        (json!({"boolean": true}), "<true>"),
        (json!({"boolean": false}), "<false>"),
        (json!({"integers": [1, 2, -3]}), "<1><2><-3>"),
        (json!({"dash": "-rf /"}), "<-rf />"),
        (json!({"dashes": ["-a", "--", "b"]}), "<-a><--><b>"),
    ] {
        let shown = succeed(&mut client, "show", arguments.clone()).await;
        assert_eq!(shown, expected, "{arguments}");
    }
}

/// RF-07 e RF-08.
async fn invalid_arguments_are_explained_to_the_agent(mode: Mode) {
    let declaration = json!({
        "command": ["sh", "-c", ": > .ran", "sh", "{{text}}", "--free={{free}}", "{{list}}"],
        "params": {
            "text": {"type": "string", "required": true, "pattern": "^[a-z]+$"},
            "free": {"type": "string"},
            "count": {"type": "integer", "minimum": 1, "maximum": 10},
            "ratio": {"type": "number", "minimum": -0.5, "maximum": 0.5},
            "flag": {"type": "boolean"},
            "list": {"type": "array", "items": "string", "pattern": "^.{0,3}$"},
            "numbers": {"type": "array", "items": "integer", "minimum": 1},
        },
    });
    let server = mode.builder(tool("strict", &declaration)).start().await;
    let cases = [
        json!({}),
        json!({"text": null}),
        json!({"text": 5}),
        json!({"text": ["a"]}),
        json!({"text": "ABC"}),
        json!({"text": ""}),
        json!({"text": "a", "free": "-x"}),
        json!({"text": "a", "free": "--output=/tmp/x"}),
        json!({"text": "a", "free": "a\u{0}b"}),
        json!({"text": "a", "count": 0}),
        json!({"text": "a", "count": 11}),
        json!({"text": "a", "count": 1.5}),
        json!({"text": "a", "count": "3"}),
        json!({"text": "a", "ratio": 0.51}),
        json!({"text": "a", "ratio": -1}),
        json!({"text": "a", "flag": "true"}),
        json!({"text": "a", "flag": 1}),
        json!({"text": "a", "list": "b"}),
        json!({"text": "a", "list": ["b", 1]}),
        json!({"text": "a", "list": ["b", "-c"]}),
        json!({"text": "a", "list": ["b", "long"]}),
        json!({"text": "a", "numbers": [1, 0]}),
        json!({"text": "a", "unknown": "b"}),
        json!({"text": "a", "Text": "b"}),
    ];
    for mut client in Client::every(&server.mcp()).await {
        for arguments in &cases {
            fail(&mut client, "strict", arguments.clone()).await;
            let ran = server.content().has(".ran");
            assert!(!ran, "o processo foi criado: {arguments}");
        }
    }
    let valid = json!({
        "text": "a", "free": "b -c", "count": 10, "ratio": -0.5, "flag": true,
        "list": ["b", "c-d"], "numbers": [1],
    });
    succeed(&mut modern(&server), "strict", valid).await;
    assert!(server.content().has(".ran"));
}

/// RF-07.
async fn malformed_calls_are_protocol_errors(mode: Mode) {
    let content = show(&["end"], &json!({}));
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let error = client.call_tool("absent", json!({})).await.unwrap_err();
        assert_eq!(error["code"], INVALID_PARAMS, "{error}");
        for arguments in [json!([]), json!(["a"]), json!("a"), json!(5), json!(true)] {
            let error = client.call_tool("show", arguments).await.unwrap_err();
            assert_eq!(error["code"], INVALID_PARAMS, "{error}");
        }
        let request = client.request("tools/call", json!({"name": "show"}));
        assert_eq!(output(&request.await.unwrap()), ("<end>", false));
    }
}

/// RF-19 e RF-20.
async fn result_reports_the_exit_code(mode: Mode) {
    let content = tools::content().file("tools/quiet.yaml", "command: [\"true\"]\n");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let script = json!({"script": "echo out; echo warning >&2"});
        assert_eq!(succeed(&mut client, "sh", script).await, "out\n");
        assert_eq!(succeed(&mut client, "quiet", json!({})).await, "");

        let script = json!({"script": "echo first; echo second >&2; exit 42"});
        let text = fail(&mut client, "sh", script).await;
        for part in ["42", "first", "second"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        fail(&mut client, "sh", json!({"script": "exit 1"})).await;
        // Encerrada por um sinal, não há código de saída.
        let script = json!({"script": "echo before; kill -9 $$"});
        let text = fail(&mut client, "sh", script).await;
        assert!(text.contains("before"), "{text}");
    }
    no_children(&server).await;
}

/// RF-21.
async fn output_that_is_not_utf_8_is_replaced(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    let mut client = modern(&server);
    let script = json!({"script": r"printf 'a\377b\303\251\303'"});
    let text = succeed(&mut client, "sh", script).await;
    assert_eq!(text, "a\u{fffd}bé\u{fffd}");
    let script = json!({"script": r"printf 'a\377b' >&2; exit 1"});
    let text = fail(&mut client, "sh", script).await;
    assert!(text.contains("a\u{fffd}b"), "{text}");
    // Bytes nulos e de controle são UTF-8 válido.
    let script = json!({"script": r"printf 'a\000\033b'"});
    assert_eq!(succeed(&mut client, "sh", script).await, "a\0\u{1b}b");
}

fn count(text: &str, wanted: char) -> usize {
    text.chars().filter(|it| *it == wanted).count()
}

fn is_marked_as_cut(text: &str) -> bool {
    text.contains("truncated")
}

/// RF-16.
async fn output_is_cut_at_the_limit(mode: Mode) {
    let builder = mode.builder(tools::content());
    let server = builder.env("WLM_TOOL_MAX_OUTPUT", "1KiB").start().await;
    let mut client = modern(&server);
    let fill = |bytes: usize, with: char| format!("head -c {bytes} /dev/zero | tr '\\0' '{with}'");

    let script = json!({"script": fill(1024, '#')});
    assert_eq!(succeed(&mut client, "sh", script).await, "#".repeat(1024));

    // Muito além do que cabe em um pipe: a tool segue até o fim.
    let script = format!("{} && : > .finished", fill(3_000_000, '#'));
    let text = succeed(&mut client, "sh", json!({"script": script})).await;
    assert_eq!(count(&text, '#'), 1024);
    assert!(is_marked_as_cut(&text), "{text}");
    assert!(server.content().has(".finished"), "a tool foi interrompida");

    // A saída de erro tem um espaço próprio, de um quarto do limite.
    let script = format!("{} >&2; {}; exit 1", fill(800, '%'), fill(1024, '#'));
    let text = fail(&mut client, "sh", json!({"script": script})).await;
    assert_eq!(
        (count(&text, '#'), count(&text, '%')),
        (1024, 256),
        "{text}"
    );
    assert!(is_marked_as_cut(&text), "{text}");
    let script = format!("{} >&2; echo resultado", fill(200_000, '%'));
    let text = succeed(&mut client, "sh", json!({"script": script})).await;
    assert_eq!(text.trim_end(), "resultado");

    // O corte não quebra uma letra ao meio de forma que invalide a resposta.
    let script =
        "printf a; for i in 1 2 3 4 5 6 7 8 9 10; do printf '%0200d' 0 | sed 's/0/é/g'; done";
    let text = succeed(&mut client, "sh", json!({"script": script})).await;
    assert!(text.starts_with("aéé"), "{text}");
    assert!((505..=512).contains(&count(&text, 'é')), "{text}");
}

/// 003, `limits`.
async fn server_file_changes_the_output_limit() {
    let content = tools::content().file("server.yaml", "limits:\n  toolMaxOutput: 2KiB\n");
    let builder = Mode::Single.builder(content);
    let server = builder.env("WLM_TOOL_MAX_OUTPUT", "1KiB").start().await;
    let script = json!({"script": "head -c 5000 /dev/zero | tr '\\0' '#'"});
    let text = succeed(&mut modern(&server), "sh", script).await;
    assert_eq!(count(&text, '#'), 2048);
}

/// RF-09.
async fn relative_program_starts_at_the_server_root(mode: Mode) {
    let declaration = json!({"command": ["./bin/show.sh", "a b"]});
    let linked = json!({"command": ["./bin/linked.sh", "c"]});
    let content = tool("direct", &declaration)
        .file("tools/linked.json", linked.to_string())
        .link("bin/linked.sh", "show.sh");
    let server = mode.builder(content).start().await;
    let mut client = modern(&server);
    assert_eq!(succeed(&mut client, "direct", json!({})).await, "<a b>");
    assert_eq!(succeed(&mut client, "linked", json!({})).await, "<c>");
}

/// RF-09 e 003 RF-04. O tipo de erro não está na spec.
async fn program_never_leaves_the_folder(mode: Mode) {
    let outside = Content::new();
    let ran = outside.path().join("ran");
    let text = format!("#!/bin/sh\n: > '{}'\n", ran.display());
    let outside = outside.script("out.sh", &text);
    // As duas pastas temporárias são vizinhas.
    let neighbour = outside.path().file_name().unwrap().to_str().unwrap();
    let up = match mode {
        Mode::Single => "..",
        Mode::Multi => "../..",
    };
    let parent = format!("./{up}/{neighbour}/out.sh");
    let hidden = format!("./bin/../{up}/{neighbour}/out.sh");
    let programs = [
        ("missing", "./bin/missing.sh"),
        ("unknown", "wlm-no-such-program"),
        ("folder", "./bin"),
        ("plain", "./bin/plain.sh"),
        ("link", "./bin/out.sh"),
        ("linked_folder", "./out/out.sh"),
        ("parent", &parent),
        ("hidden_parent", &hidden),
    ];
    let mut content = tools::content()
        .file("bin/plain.sh", "#!/bin/sh\necho plain\n")
        .link("bin/out.sh", outside.path().join("out.sh"))
        .link("out", outside.path());
    for (name, program) in programs {
        let declaration = json!({"command": [program]});
        content = content.file(&format!("tools/{name}.json"), declaration.to_string());
    }
    let server = mode.builder(content).start().await;
    let mut client = modern(&server);
    for (name, _) in programs {
        refuse(&mut client, name, json!({})).await;
    }
    assert!(!ran.exists(), "um programa de fora da pasta foi executado");
    // As falhas não afetam as demais tools nem deixam processos.
    let script = json!({"script": "echo ok"});
    assert_eq!(succeed(&mut client, "sh", script).await, "ok\n");
    no_children(&server).await;
}

/// 004 RF-20 e critério de aceite de 2025-03-26.
async fn batch_calls_tools_in_order(mode: Mode) {
    let server = mode.builder(tools::content()).start().await;
    let session = Session::open(&server.mcp(), "2025-03-26").await;
    let call = |id: i64, text: &str| message(json!(id), "tools/call", tools::script(text));
    let batch = json!([
        call(1, "sleep 0.2; echo x >> .order; cat .order"),
        call(2, "echo y >> .order; cat .order"),
        call(3, "exit 1"),
    ]);
    let messages = session.post(batch).send().await.messages();
    let find = |id: i64| messages.iter().find(|it| it["id"] == id).unwrap();
    assert_eq!(messages.len(), 3, "{messages:?}");
    assert_eq!(output(&find(1)["result"]), ("x\n", false));
    assert_eq!(output(&find(2)["result"]), ("x\ny\n", false));
    assert!(output(&find(3)["result"]).1);
}

/// O Linux recusa argumentos acima de 128 KiB; o macOS, não.
async fn huge_argument_does_not_break_the_server() {
    let params = json!({"text": {"type": "string"}});
    let content = show(&["{{text}}"], &params);
    let builder = Mode::Single.builder(content);
    let server = builder.env("WLM_TOOL_MAX_OUTPUT", "2MiB").start().await;
    let mut client = modern(&server);
    let text = "a".repeat(700 * 1024);
    let result = client.call_tool("show", json!({"text": text})).await;
    match result {
        Ok(result) => {
            let (shown, is_error) = output(&result);
            assert!(is_error || shown == format!("<{text}>"), "chegou alterado");
        }
        Err(error) => assert!(error["code"].is_i64()),
    }
    let shown = succeed(&mut client, "show", json!({"text": "b"})).await;
    assert_eq!(shown, "<b>");
}
