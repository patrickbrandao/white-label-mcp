//! Um cliente do SDK oficial (`rmcp`) lista e chama tools, com a pasta de exemplo
//! da conformidade (004, critérios de aceite).

#[macro_use]
mod common;

use common::{Content, FOLDER, Mode};
use rmcp::{
    ClientLifecycleMode, ClientServiceExt,
    model::{CallToolRequestParams, ProtocolVersion},
    transport::StreamableHttpClientTransport,
};
use serde_json::{Value, json};

mcp_tests! {
    ignore = "aguarda a tarefa 025";
    both_modes: [sdk_lists_and_calls_tools]
}

async fn sdk_lists_and_calls_tools(mode: Mode) {
    let server = mode.builder(Content::example()).start().await;
    let url = match mode {
        Mode::Single => server.url("/mcp"),
        Mode::Multi => server.url(&format!("/{FOLDER}/mcp")),
    };
    let newest = ClientLifecycleMode::Discover {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
    };
    for lifecycle in [newest, ClientLifecycleMode::Initialize] {
        let transport = StreamableHttpClientTransport::from_uri(url.clone());
        let client = ().serve_with_lifecycle(transport, lifecycle).await.unwrap();
        let tools = client.list_all_tools().await.unwrap();
        for (name, arguments, expected, is_error) in [
            (
                "test_simple_text",
                json!({}),
                "This is a simple text response for testing.",
                false,
            ),
            (
                "test_with_arguments",
                json!({"text": "a $(b) \"c\"\nd", "count": 2}),
                "a $(b) \"c\"\nd\n2\n",
                false,
            ),
            (
                "test_error_handling",
                json!({}),
                "This tool intentionally returns an error for testing",
                true,
            ),
        ] {
            assert!(tools.iter().any(|tool| tool.name == name), "{name}");
            let Value::Object(arguments) = arguments else {
                unreachable!();
            };
            let params = CallToolRequestParams::new(name).with_arguments(arguments);
            let result = client.call_tool(params).await.unwrap();
            assert_eq!(result.is_error.unwrap_or_default(), is_error, "{result:?}");
            let content = serde_json::to_value(&result.content).unwrap();
            let text = content[0]["text"].as_str().unwrap();
            if is_error {
                assert!(text.contains(expected), "{text}");
            } else {
                assert_eq!(text, expected);
            }
        }
        client.cancel().await.unwrap();
    }
}
