//! Skills pela extensão oficial e pelas tools automáticas (007 RF-11 a RF-17 e
//! RF-20).

#[macro_use]
mod common;

use common::{
    Content, Mode, eventually,
    mcp::{Client, INVALID_PARAMS, values},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mcp_tests! {
    both_modes: [
        digests_match_the_content,
        digest_follows_a_change,
        clients_without_the_extension_use_the_tools,
        skill_tools_can_be_turned_off,
        paths_outside_the_skill_do_not_exist,
    ]
}

const SKILL: &str =
    "---\nname: demo\ndescription: Example.\nlicense: MIT\nmetadata:\n  a: [1, x]\n---\nUse it.\n";

fn content() -> Content {
    Content::new()
        .file("skills/demo/SKILL.md", SKILL)
        .file("skills/demo/docs/guia rápido.md", "Olá, 世界.")
        .file("skills/demo/data.bin", [0xff, 0, 1])
}

async fn skill(client: &mut Client) -> Value {
    let params = json!({"uri": "skill://demo/SKILL.md"});
    let result = client.request("skills/get", params).await.unwrap();
    result["skill"].clone()
}

fn digest(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    let hex: String = hash.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

/// RF-11, RF-13 e RF-20.
async fn digests_match_the_content(mode: Mode) {
    let server = mode.builder(content()).start().await;
    let mut client = Client::Modern(server.mcp());
    let skill = skill(&mut client).await;
    let front = json!({
        "name": "demo", "description": "Example.", "license": "MIT", "metadata": {"a": [1, "x"]},
    });
    assert_eq!(skill["frontmatter"], front);
    let files = skill["resources"].as_array().unwrap();
    assert_eq!(files.len(), 3, "{files:?}");
    let texts = [SKILL.as_bytes(), "Olá, 世界.".as_bytes(), &[0xff, 0, 1]];
    for text in texts {
        let found = files.iter().find(|file| file["digest"] == digest(text));
        let file = found.unwrap_or_else(|| panic!("{files:?}"));
        assert_eq!(file["size"], text.len());
        let read = client.read(file["uri"].as_str().unwrap()).await.unwrap();
        match std::str::from_utf8(text) {
            Ok(text) => assert_eq!(read["text"], text),
            Err(_) => assert_eq!(read["blob"], "/wAB"),
        }
    }
    let list = client.request("skills/list", json!({})).await.unwrap();
    assert_eq!(list["skills"], json!([skill]));
    let listed = client.list("resources").await;
    assert_eq!(values(&listed, "uri"), ["skill://demo/SKILL.md"]);
    let unknown = json!({"uri": "skill://other/SKILL.md"});
    let error = client.request("skills/get", unknown).await.unwrap_err();
    assert_eq!(error["code"], INVALID_PARAMS);
}

/// RF-14.
async fn digest_follows_a_change(mode: Mode) {
    let server = mode.fast(content()).start().await;
    let mut client = Client::Modern(server.mcp());
    skill(&mut client).await;
    let path = "skills/demo/data.bin";
    server.content().write(path, "changed");
    eventually("o digest não mudou", async || {
        let text = skill(&mut client).await.to_string();
        text.contains(&digest(b"changed")).then_some(())
    })
    .await;
    let text = client.text("skill://demo/data.bin").await.unwrap();
    assert_eq!(text, "changed");
}

/// RF-16, em todas as versões.
async fn clients_without_the_extension_use_the_tools(mode: Mode) {
    let server = mode.builder(content()).start().await;
    for mut client in Client::every(&server.mcp()).await {
        let tools = client.list("tools").await;
        assert_eq!(values(&tools, "name"), ["list_skills", "read_skill"]);
        let list = client.call_tool("list_skills", json!({})).await.unwrap();
        let text = list["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("demo") && text.contains("Example."), "{text}");
        for (arguments, expected) in [
            (json!({"name": "demo"}), SKILL),
            (
                json!({"name": "demo", "file": "docs/guia rápido.md"}),
                "Olá, 世界.",
            ),
        ] {
            let read = client.call_tool("read_skill", arguments).await.unwrap();
            assert_eq!(read["content"][0]["text"], expected);
        }
        let binary = json!({"name": "demo", "file": "data.bin"});
        let read = client.call_tool("read_skill", binary).await.unwrap();
        assert_eq!(read["isError"], true, "{read}");
        let text = client.text("skill://demo/SKILL.md").await.unwrap();
        assert_eq!(text, SKILL);
    }
}

/// RF-17: o arquivo do servidor vale sobre a variável.
async fn skill_tools_can_be_turned_off(mode: Mode) {
    for (variable, file, expected) in [
        ("false", "name: x\n", 0),
        ("false", "skillTools: true\n", 2),
        ("true", "skillTools: false\n", 0),
    ] {
        let content = content().file("server.yaml", file);
        let builder = mode.builder(content).env("WLM_SKILL_TOOLS", variable);
        let server = builder.start().await;
        let tools = server.mcp().list("tools").await;
        assert_eq!(tools.len(), expected, "{variable}, {file}");
    }
}

/// 003 RF-04 e critério de aceite de 007.
async fn paths_outside_the_skill_do_not_exist(mode: Mode) {
    let outside = Content::new().file("secret.md", "SECRET");
    let content = content()
        .file("resources/secret.md", "SECRET")
        .link("skills/demo/far.md", outside.path().join("secret.md"))
        .link("skills/demo/near.md", "../../resources/secret.md");
    let server = mode.builder(content).start().await;
    for mut client in Client::every(&server.mcp()).await {
        for file in [
            "far.md",
            "near.md",
            "../../resources/secret.md",
            "/etc/hosts",
            "",
        ] {
            let arguments = json!({"name": "demo", "file": file});
            let read = client.call_tool("read_skill", arguments).await;
            let text = format!("{read:?}");
            assert!(!text.contains("SECRET"), "{file}: {text}");
            assert!(read.is_err() || text.contains("isError"), "{file}: {text}");
            let encoded = file.replace("..", "%2e%2e").replace('/', "%2f");
            for path in [file, &encoded] {
                let uri = format!("skill://demo/{path}");
                let error = client.read(&uri).await.unwrap_err();
                assert_eq!(error["code"], client.not_found(), "{uri}: {error}");
            }
        }
    }
}
