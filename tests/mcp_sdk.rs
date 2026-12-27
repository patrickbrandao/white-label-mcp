//! Um cliente do SDK oficial (`rmcp`) usa o servidor sem ajustes, com a pasta de
//! exemplo da conformidade (001, Stack, e 004, critérios de aceite).

#[macro_use]
mod common;

use common::{Content, Mode, Server};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt, RoleClient,
    model::{
        GetPromptRequestParams, ProtocolVersion, ReadResourceRequestParams, ServerNotification,
        SubscriptionFilter,
    },
    service::RunningService,
    transport::StreamableHttpClientTransport,
};
use serde_json::{Value, json};

mcp_tests! {
    ignore = "aguarda a tarefa 015";
    both_modes: [
        sdk_uses_the_newest_version,
        sdk_uses_a_session,
        sdk_receives_change_notices,
    ]
}

type Client = RunningService<RoleClient, ()>;

async fn connect(server: &Server, mode: Mode, lifecycle: ClientLifecycleMode) -> Client {
    let url = match mode {
        Mode::Single => server.url("/mcp"),
        Mode::Multi => server.url(&format!("/{}/mcp", common::FOLDER)),
    };
    let transport = StreamableHttpClientTransport::from_uri(url);
    ().serve_with_lifecycle(transport, lifecycle).await.unwrap()
}

fn newest() -> ClientLifecycleMode {
    ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    }
}

/// Lista e lê um item de cada tipo. As tools são chamadas na fase 3.
async fn use_content(client: &Client) {
    let tools = client.list_all_tools().await.unwrap();
    let tool = tools.iter().find(|tool| tool.name == "test_with_arguments");
    let schema = Value::Object((*tool.unwrap().input_schema).clone());
    assert_eq!(schema["properties"]["count"]["maximum"], 10);

    let prompts = client.list_all_prompts().await.unwrap();
    let names: Vec<_> = prompts.iter().map(|prompt| prompt.name.as_str()).collect();
    assert_eq!(names, ["test_prompt_with_arguments", "test_simple_prompt"]);
    let Value::Object(arguments) = json!({"arg1": "x", "arg2": "y"}) else {
        unreachable!();
    };
    let params = GetPromptRequestParams::new(names[0]).with_arguments(arguments);
    let prompt = client.get_prompt(params).await.unwrap();
    let message = serde_json::to_value(&prompt.messages[0]).unwrap();
    assert_eq!(message["role"], "user");
    let text = message["content"]["text"].as_str().unwrap().trim_end();
    assert_eq!(text, "Prompt with arguments: arg1='x', arg2='y'");

    let resources = client.list_all_resources().await.unwrap();
    let find = |name: &str| {
        let uri = format!("wlm://resources/{name}");
        let found = resources.iter().find(|resource| resource.uri == uri);
        found.unwrap_or_else(|| panic!("falta {uri}")).uri.clone()
    };
    let expected = [
        ("static-text.txt", "text", "text/plain"),
        ("static-binary.png", "blob", "image/png"),
    ];
    for (name, field, kind) in expected {
        let params = ReadResourceRequestParams::new(find(name));
        let result = client.read_resource(params).await.unwrap();
        let content = serde_json::to_value(&result.contents[0]).unwrap();
        assert_eq!(content["mimeType"], kind, "{content}");
        assert!(content[field].is_string(), "{content}");
    }
    let params = ReadResourceRequestParams::new("wlm://resources/absent.txt");
    assert!(client.read_resource(params).await.is_err());
}

async fn sdk_uses_the_newest_version(mode: Mode) {
    let server = mode.builder(Content::example()).start().await;
    let client = connect(&server, mode, newest()).await;
    use_content(&client).await;
    client.cancel().await.unwrap();
}

async fn sdk_uses_a_session(mode: Mode) {
    let server = mode.builder(Content::example()).start().await;
    let client = connect(&server, mode, ClientLifecycleMode::Initialize).await;
    let info = client.peer_info().unwrap();
    let info = serde_json::to_value(&*info).unwrap();
    assert!(info.to_string().contains("Conformance example"), "{info}");
    use_content(&client).await;
    client.cancel().await.unwrap();
}

async fn sdk_receives_change_notices(mode: Mode) {
    let server = mode.fast(Content::example()).start().await;
    let client = connect(&server, mode, newest()).await;
    client.list_all_prompts().await.unwrap();
    let filter = SubscriptionFilter::builder().prompts_list_changed().build();
    let mut subscription = client.listen(filter).await.unwrap();
    server.content().write("prompts/new.md", "New.");
    let notice = tokio::time::timeout(common::LIMIT, subscription.next()).await;
    let notice = notice.unwrap().unwrap().unwrap();
    assert!(
        matches!(notice, ServerNotification::PromptListChangedNotification(_)),
        "{notice:?}"
    );
    subscription.cancel().await.unwrap();
    client.cancel().await.unwrap();
}
