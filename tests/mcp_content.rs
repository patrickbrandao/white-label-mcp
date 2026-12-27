//! Listas, prompts e resources, iguais em todas as versões do MCP
//! (004 RF-04, 005 RF-06 e RF-07, 006 RF-03 e 007 RF-01 a RF-10).

#[macro_use]
mod common;

use base64::{Engine, engine::general_purpose::STANDARD};
use common::{
    Content, Mode,
    mcp::{Client, INVALID_PARAMS, MODERN, values},
};
use serde_json::{Value, json};

mcp_tests! {
    both_modes: [
        lists_are_sorted_and_complete,
        long_lists_come_in_pages,
        prompts_replace_their_arguments,
        prompt_arguments_are_checked,
        invalid_prompts_are_not_published,
        resources_come_as_text_or_blob,
        resource_descriptions_come_from_the_file,
        large_resources_arrive_intact,
        paths_outside_the_folder_do_not_exist,
        symbolic_links_stay_inside_the_folder,
        symbolic_link_loop_ends,
    ]
    once: [large_resources_are_not_loaded_whole]
}

fn uri(path: &str) -> String {
    format!("wlm://resources/{path}")
}

async fn lists_are_sorted_and_complete(mode: Mode) {
    let content = Content::new()
        .file("prompts/beta.md", "B")
        .file("prompts/alpha.md", "---\ndescription: First\n---\nA")
        .file("prompts/.hidden.md", "H")
        .file("prompts/notes.txt", "Not a prompt")
        .file("resources/b.txt", "b")
        .file("resources/a/z.txt", "z")
        .file("resources/a/deep/er/x.txt", "x")
        .file("resources/.hidden.txt", "h")
        .file("resources/.git/config", "h")
        .file(
            "tools.yaml",
            "tools:\n  - name: zip\n    description: Z\n    command: [\"echo\"]\n",
        )
        .file(
            "tools/add.yaml",
            "description: A\ncommand: [\"echo\", \"{{text}}\"]\n\
             params:\n  text:\n    type: string\n    required: true\n",
        );
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let prompts = client.list("prompts").await;
        assert_eq!(values(&prompts, "name"), ["alpha", "beta"]);
        assert_eq!(prompts[0]["description"], "First");

        let resources = client.list("resources").await;
        let expected = ["a/deep/er/x.txt", "a/z.txt", "b.txt"].map(uri);
        assert_eq!(values(&resources, "uri"), expected);
        assert!(resources.iter().all(|item| item["name"].is_string()));

        let tools = client.list("tools").await;
        assert_eq!(values(&tools, "name"), ["add", "zip"]);
        let schema = &tools[0]["inputSchema"];
        assert_eq!(schema["type"], "object");
        assert_eq!(schema["properties"]["text"]["type"], "string");
        assert_eq!(schema["required"], json!(["text"]));
        assert_eq!(tools[1]["inputSchema"]["type"], "object");

        let templates = client.request("resources/templates/list", json!({}));
        assert_eq!(templates.await.unwrap()["resourceTemplates"], json!([]));
    }
}

async fn long_lists_come_in_pages(mode: Mode) {
    let names: Vec<_> = (0..1200).map(|index| format!("{index:04}")).collect();
    let mut content = Content::new();
    for name in &names {
        content = content.file(&format!("resources/{name}.txt"), "x");
    }
    let server = mode.builder(content).start().await;
    let expected: Vec<_> = names.iter().map(|n| uri(&format!("{n}.txt"))).collect();
    for mut client in Client::every(&server.mcp()).await {
        let pages = client.pages("resources").await;
        assert!(pages.len() > 1, "{}: uma só página", client.version());
        assert!(pages.iter().all(|page| !page.is_empty()));
        assert_eq!(values(&pages.concat(), "uri"), expected);
    }
}

/// 007 RF-02, RF-03 e RF-21.
async fn prompts_replace_their_arguments(mode: Mode) {
    let content = Content::new().file(
        "prompts/mix.md",
        "---\ndescription: Mix\narguments:\n  - name: a\n    description: First\n    \
         required: true\n  - name: b-2\n---\n[{{a}}] [{{b-2}}] [{{a}}] [{{ a }}] {single}",
    );
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let list = client.list("prompts").await;
        let arguments = &list[0]["arguments"];
        assert_eq!(arguments[0]["name"], "a");
        assert_eq!(arguments[0]["description"], "First");
        assert_eq!(arguments[0]["required"], true);
        assert_eq!(arguments[1]["name"], "b-2");
        assert_ne!(arguments[1]["required"], true);

        // O valor que parece uma marcação não é trocado de novo.
        let value = "{{b-2}} \"$1\"\n\\ é";
        let arguments = json!({"a": value, "b-2": "{{a}}"});
        let text = client.prompt("mix", arguments).await.unwrap();
        let expected = format!("[{value}] [{{{{a}}}}] [{value}] [{{{{ a }}}}] {{single}}");
        assert_eq!(text.trim_end(), expected);
        // RF-04: opcional ausente.
        let text = client.prompt("mix", json!({"a": "1"})).await.unwrap();
        assert_eq!(text.trim_end(), "[1] [] [1] [{{ a }}] {single}");
    }
}

/// 007 RF-04.
async fn prompt_arguments_are_checked(mode: Mode) {
    let content = Content::new()
        .file(
            "prompts/strict.md",
            "---\ndescription: S\narguments:\n  - name: text\n    required: true\n---\n{{text}}",
        )
        .file("prompts/plain.md", "Plain.");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        for arguments in [json!({}), json!({"other": "x"})] {
            let error = client.prompt("strict", arguments).await.unwrap_err();
            assert_eq!(error["code"], INVALID_PARAMS, "{error}");
        }
        let error = client.prompt("absent", json!({})).await.unwrap_err();
        assert_eq!(error["code"], INVALID_PARAMS, "{error}");
        let error = client.request("prompts/get", json!({})).await.unwrap_err();
        // Em 2026-07-28, falta também o cabeçalho com o nome.
        assert!(error["code"].is_i64(), "{error}");

        // `arguments` é opcional no protocolo.
        let result = client.request("prompts/get", json!({"name": "plain"}));
        let text = result.await.unwrap()["messages"][0]["content"]["text"].take();
        assert_eq!(text.as_str().unwrap().trim_end(), "Plain.");
    }
}

/// 007 RF-01 e RF-05, 005 RF-07 e RF-15: só o item inválido sai do ar.
async fn invalid_prompts_are_not_published(mode: Mode) {
    let content = Content::new()
        .file("prompts/good.md", "Good.")
        .file("prompts/undeclared.md", "Hello, {{name}}.")
        .file("prompts/header.md", "---\narguments: [\n---\nBroken.")
        .file("prompts/bad name.md", "Bad.")
        .file("prompts/huge.md", "x".repeat(5000));
    let builder = mode.builder(content).env("WLM_CACHE_MAX_FILE", "4KiB");
    let server = builder.start().await;
    for mut client in Client::every(&server.mcp()).await {
        let prompts = client.list("prompts").await;
        assert_eq!(values(&prompts, "name"), ["good"]);
        for name in ["undeclared", "header", "bad name", "huge"] {
            let error = client.prompt(name, json!({})).await.unwrap_err();
            assert_eq!(error["code"], INVALID_PARAMS, "{name}: {error}");
        }
    }
    for name in ["undeclared.md", "header.md", "huge.md"] {
        let cites = |event: &Value| event["level"] == "error" && event.to_string().contains(name);
        server.wait_log(name, cites).await;
    }
}

/// 007 RF-06 a RF-08 e RF-22.
async fn resources_come_as_text_or_blob(mode: Mode) {
    let binary = [0x89, b'P', b'N', b'G', 0, 0xff, 0xfe];
    let content = Content::new()
        .file("resources/note.txt", "Olá, \"世界\"\n\t\u{1}")
        .file("resources/guide.md", "# Guide")
        .file("resources/image.png", binary)
        .file("resources/unknown.zzz", "text")
        .file("resources/noextension", binary)
        .file("resources/empty.txt", "")
        .file("resources/a b/ç%.txt", "special");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let list = client.list("resources").await;
        let kind = |uri: &str| {
            let item = list.iter().find(|item| item["uri"] == uri);
            item.unwrap_or_else(|| panic!("falta {uri}"))
                .get("mimeType")
        };
        for (path, expected, listed) in [
            ("note.txt", "text/plain", true),
            ("guide.md", "text/markdown", true),
            ("image.png", "image/png", true),
            ("unknown.zzz", "text/plain", false),
            ("noextension", "application/octet-stream", false),
            ("empty.txt", "text/plain", true),
        ] {
            let uri = uri(path);
            let content = client.read(&uri).await.unwrap();
            assert_eq!(content["mimeType"], expected, "{path}");
            assert_eq!(kind(&uri), listed.then_some(&json!(expected)), "{path}");
        }

        let text = client.text(&uri("note.txt")).await.unwrap();
        assert_eq!(text, "Olá, \"世界\"\n\t\u{1}");
        assert_eq!(client.text(&uri("empty.txt")).await.unwrap(), "");
        let content = client.read(&uri("image.png")).await.unwrap();
        assert!(content.get("text").is_none(), "{content}");
        assert_eq!(content["blob"], STANDARD.encode(binary));

        // A URI codificada é a que aparece na lista.
        let encoded = uri("a%20b/%C3%A7%25.txt");
        assert!(kind(&encoded).is_some());
        assert_eq!(client.text(&encoded).await.unwrap(), "special");
    }
}

/// 007 RF-09.
async fn resource_descriptions_come_from_the_file(mode: Mode) {
    let content = Content::new()
        .file("resources/manual/setup.md", "Setup")
        .file("resources/data.zzz", "{}")
        .file(
            "resources.yaml",
            "resources:\n  manual/setup.md:\n    title: Setup manual\n    \
             description: Step by step\n  data.zzz:\n    mimeType: application/json\n  \
             missing.txt:\n    title: Missing\n",
        );
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let list = client.list("resources").await;
        assert_eq!(list.len(), 2, "{list:?}");
        // `title` só existe a partir de 2025-06-18.
        let title = (client.version() >= "2025-06-18").then_some("Setup manual");
        assert_eq!(list[1]["title"].as_str(), title);
        assert_eq!(list[1]["description"], "Step by step");
        assert_eq!(list[0]["mimeType"], "application/json");
        let content = client.read(&uri("data.zzz")).await.unwrap();
        assert_eq!(content["mimeType"], "application/json");
    }
    let warns =
        |event: &Value| event["level"] == "warn" && event.to_string().contains("missing.txt");
    server.wait_log("aviso de caminho inexistente", warns).await;
}

/// 005 RF-06: lidos em partes, e por isso com cortes no meio do conteúdo.
async fn large_resources_arrive_intact(mode: Mode) {
    let text = "Linha com \"aspas\", \\barras\\, 世界 e \u{1f600}\u{1}\n".repeat(6000);
    // Só o último byte impede que seja texto.
    let almost = [text.as_bytes(), &[0xff]].concat();
    let binary: Vec<u8> = (0..300_001_u32).map(|i| (i * 7 % 251) as u8).collect();
    let content = Content::new()
        .file("resources/text.txt", &text)
        .file("resources/almost.zzz", &almost)
        .file("resources/binary.bin", &binary);
    let builder = mode.builder(content).env("WLM_CACHE_MAX_FILE", "1KiB");
    let server = builder.start().await;
    for mut client in Client::every(&server.mcp()).await {
        // Sem `assert_eq!`, que escreveria o conteúdo inteiro.
        assert!(client.text(&uri("text.txt")).await.unwrap() == text);
        for (path, expected) in [("almost.zzz", &almost), ("binary.bin", &binary)] {
            let content = client.read(&uri(path)).await.unwrap();
            assert!(content.get("text").is_none(), "{path}");
            assert_eq!(content["mimeType"], "application/octet-stream", "{path}");
            let blob = STANDARD.decode(content["blob"].as_str().unwrap()).unwrap();
            assert!(blob == *expected, "{path}");
        }
    }
}

/// 005 RF-06: com o cliente parado no meio, só uma parte está na RAM.
async fn large_resources_are_not_loaded_whole() {
    const SIZE: usize = 48 * 1024 * 1024;
    let content = Content::new()
        .file("resources/small.txt", "small")
        .file("resources/large.txt", vec![b'x'; SIZE]);
    let server = Mode::Single.builder(content).start().await;
    let read = |path: &str| {
        let endpoint = server.mcp();
        endpoint.call("resources/read", json!({"uri": uri(path)}))
    };
    read("small.txt").send().await.result();
    let before = server.resident_memory();

    let mut response = read("large.txt").open().await;
    assert_eq!(response.status(), 200, "{MODERN}");
    let mut received = response.chunk().await.unwrap().unwrap().len();
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let used = server.resident_memory().saturating_sub(before);
    while let Some(bytes) = response.chunk().await.unwrap() {
        received += bytes.len();
    }
    assert!(received > SIZE, "{received}");
    assert!(used < 8 * 1024, "{used} KiB");
}

/// 007 RF-10 e 003 RF-03.
async fn paths_outside_the_folder_do_not_exist(mode: Mode) {
    let content = Content::new()
        .file("INSTRUCTIONS.md", "SECRET")
        .file("server.yaml", "name: SECRET\n")
        .file("resources/note.txt", "note")
        .file("resources/a/b.txt", "b")
        .file("resources/.hidden.txt", "SECRET")
        .file("skills/demo/notes.txt", "SECRET");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        assert_eq!(client.text(&uri("note.txt")).await.unwrap(), "note");
        for path in [
            "absent.txt",
            "",
            "a",
            "a/",
            "../INSTRUCTIONS.md",
            "a/../../INSTRUCTIONS.md",
            "a/../note.txt",
            "%2e%2e/INSTRUCTIONS.md",
            "%2E%2E%2FINSTRUCTIONS.md",
            "..%2fINSTRUCTIONS.md",
            "..%5cINSTRUCTIONS.md",
            "%252e%252e/INSTRUCTIONS.md",
            "a%2fb.txt",
            ".hidden.txt",
            "%2ehidden.txt",
            "/etc/passwd",
            "note.txt%00",
            "note.txt%0a",
            "note.txt?x",
            "note.txt#x",
            "%zz",
            "%",
        ] {
            assert_not_found(&mut client, &uri(path)).await;
        }
        for uri in [
            "file:///etc/passwd",
            "/etc/passwd",
            "wlm://other/note.txt",
            "wlm://resources",
            "WLM://RESOURCES/../INSTRUCTIONS.md",
            "skill://demo/../../INSTRUCTIONS.md",
            "skill://../INSTRUCTIONS.md",
            "note.txt",
        ] {
            assert_not_found(&mut client, uri).await;
        }
    }
}

async fn assert_not_found(client: &mut Client, uri: &str) {
    let (version, code) = (client.version(), client.not_found());
    let error = match client.read(uri).await {
        Err(error) => error,
        Ok(content) => panic!("{version}: {uri} devolveu {content}"),
    };
    assert_eq!(error["code"], code, "{version}: {uri}: {error}");
    assert_eq!(error["data"]["uri"], uri, "{version}: {error}");
}

/// 003 RF-04.
async fn symbolic_links_stay_inside_the_folder(mode: Mode) {
    let outside = Content::new()
        .file("secret.txt", "SECRET")
        .file("prompt.md", "SECRET");
    let content = Content::new()
        .file("resources/real/note.txt", "note")
        .link("resources/inside.txt", "real/note.txt")
        .link("resources/folder", "real")
        .link("resources/outside.txt", outside.path().join("secret.txt"))
        .link("resources/outside", outside.path())
        .link("resources/system", "/etc")
        .link("resources/broken.txt", "absent.txt")
        .link("prompts/leak.md", outside.path().join("prompt.md"))
        .file("prompts/good.md", "Good.");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let list = client.list("resources").await;
        let expected = ["folder/note.txt", "inside.txt", "real/note.txt"].map(uri);
        assert_eq!(values(&list, "uri"), expected);
        for uri in expected {
            assert_eq!(client.text(&uri).await.unwrap(), "note", "{uri}");
        }
        for path in [
            "outside.txt",
            "outside/secret.txt",
            "system/hosts",
            "broken.txt",
        ] {
            assert_not_found(&mut client, &uri(path)).await;
        }
        assert_eq!(values(&client.list("prompts").await, "name"), ["good"]);
        assert!(client.prompt("leak", json!({})).await.is_err());
    }
}

/// Um link para a própria pasta não pode prender a leitura nem publicar sem fim.
async fn symbolic_link_loop_ends(mode: Mode) {
    let content = Content::new()
        .file("resources/note.txt", "note")
        .link("resources/loop", ".")
        .link("resources/self", "self");
    let server = mode.builder(content).start().await;
    let list = server.mcp().list("resources").await;
    let uris = values(&list, "uri");
    assert!(uris.contains(&uri("note.txt").as_str()), "{uris:?}");
    assert!(uris.len() < 100, "{}", uris.len());
}
