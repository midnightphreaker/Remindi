use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use http::{HeaderName, HeaderValue};
use remindi::{
    app::{AppState, run},
    clock::{FixedClock, IdGenerator},
    config::BootstrapConfig,
    db::DatabaseManager,
    http::router::build_router,
    mcp::{schemas::TOOL_NAMES, server::McpWorkload},
};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use time::macros::datetime;
use tokio::{net::TcpListener, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

const TOKEN: &str = "task-six-mcp-token";
const INITIALIZE: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"remindi-contract","version":"1.0"}}}"#;

#[derive(Default)]
struct SequenceIds(AtomicU64);

impl IdGenerator for SequenceIds {
    fn next_id(&self) -> Uuid {
        Uuid::from_u128(self.0.fetch_add(1, Ordering::Relaxed).into())
    }
}

struct Fixture {
    base_url: String,
    workload: Arc<McpWorkload>,
    shutdown: CancellationToken,
    server: JoinHandle<std::io::Result<()>>,
}

impl Fixture {
    async fn stop(self) {
        self.shutdown.cancel();
        self.server
            .await
            .expect("server task joins")
            .expect("server drains");
    }
}

async fn fixture() -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("local address");
    let allowed_host = address.to_string();
    let directory = std::env::temp_dir().join(format!("remindi-transport-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&directory).expect("temporary directory");
    let config = Arc::new(
        BootstrapConfig::from_pairs([
            ("REMINDI_OWNER_ID", "owner-a"),
            ("REMINDI_MCP_TOKEN", TOKEN),
            (
                "REMINDI_DB_PATH",
                directory.join("remindi.db").to_str().expect("UTF-8 path"),
            ),
            ("REMINDI_HTTP_ALLOWED_HOSTS", allowed_host.as_str()),
            ("REMINDI_WEBUI_ENABLE", "false"),
        ])
        .expect("test configuration"),
    );
    let database = Arc::new(
        DatabaseManager::open(config.database_path())
            .await
            .expect("database opens"),
    );
    let state = AppState::new(
        config,
        Arc::new(FixedClock::new(datetime!(2026-07-19 06:00 UTC))),
        Arc::new(SequenceIds::default()),
    )
    .with_database(database);
    let workload = Arc::new(McpWorkload::new(&state).expect("MCP workload assembles"));
    let state = state.with_mcp(Arc::clone(&workload));
    state.set_ready(true);

    let shutdown = CancellationToken::new();
    let server = tokio::spawn(run(
        listener,
        build_router(state),
        shutdown.clone().cancelled_owned(),
    ));
    Fixture {
        base_url: format!("http://{address}"),
        workload,
        shutdown,
        server,
    }
}

async fn client(base_url: &str) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    let mut headers = HashMap::new();
    headers.insert(
        HeaderName::from_static("x-request-id"),
        HeaderValue::from_static("req_transport_contract"),
    );
    let transport = StreamableHttpClientTransport::from_config(
        StreamableHttpClientTransportConfig::with_uri(format!("{base_url}/mcp"))
            .auth_header(TOKEN)
            .custom_headers(headers),
    );
    ().serve(transport).await.expect("initialize succeeds")
}

async fn call_tool(
    client: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
    name: &'static str,
    arguments: Value,
) -> rmcp::model::CallToolResult {
    client
        .call_tool(
            CallToolRequestParams::new(name)
                .with_arguments(serde_json::from_value(arguments).expect("arguments object")),
        )
        .await
        .expect("MCP tool result")
}

#[tokio::test]
async fn nested_add_and_complete_accept_objects_over_streamable_http() {
    let fixture = fixture().await;
    let client = client(&fixture.base_url).await;
    for (case, locator) in [
        (
            "uri",
            json!({"reference_uri": "https://example.test/result"}),
        ),
        ("hash", json!({"content_hash": "a".repeat(64)})),
    ] {
        let added = call_tool(
            &client,
            "remindi_add",
            json!({
                "project_id": "nested-contract",
                "message": "Check nested MCP input",
                "trigger": {"type": "after_elapsed", "after_seconds": 600},
                "idempotency_key": format!("nested-add-{case}")
            }),
        )
        .await;
        assert_eq!(added.is_error, Some(false), "{added:?}");
        let added = &added.structured_content.expect("structured add")["data"]["remindi"];
        let mut evidence = json!({
            "type": "test_result",
            "summary": "The nested trigger was accepted",
            "observed_at": "2026-07-19T06:00:00Z"
        });
        evidence
            .as_object_mut()
            .unwrap()
            .extend(locator.as_object().unwrap().clone());
        let completed = call_tool(
            &client,
            "remindi_complete",
            json!({
                "remindi_id": added["id"],
                "expected_version": added["version"],
                "evidence": evidence,
                "idempotency_key": format!("nested-complete-{case}")
            }),
        )
        .await;
        assert_eq!(completed.is_error, Some(false), "{completed:?}");
        let completed = completed.structured_content.expect("structured completion");
        assert_eq!(completed["data"]["remindi"]["state"], "completed");
        assert_eq!(completed["data"]["remindi"]["version"], 2);
    }
    client.cancel().await.expect("client disconnects");
    fixture.stop().await;
}

#[tokio::test]
async fn stringified_nested_arguments_report_field_and_type_without_echoing_input() {
    let fixture = fixture().await;
    let client = client(&fixture.base_url).await;
    for (name, field, arguments) in [
        (
            "remindi_add",
            "trigger",
            json!({
                "project_id": "nested-contract", "message": "Check validation",
                "idempotency_key": "bad-nested-trigger",
                "trigger": "{\"type\":\"after_elapsed\",\"after_seconds\":600,\"private-value\":true}"
            }),
        ),
        (
            "remindi_complete",
            "evidence",
            json!({
                "remindi_id": "00000000-0000-0000-0000-000000000001", "expected_version": 1,
                "idempotency_key": "bad-nested-evidence",
                "evidence": "{\"summary\":\"private-value\"}"
            }),
        ),
    ] {
        let result = call_tool(&client, name, arguments).await;
        assert_eq!(result.is_error, Some(true));
        assert!(!format!("{result:?}").contains("private-value"));
        let body = result.structured_content.expect("structured error");
        assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
        assert_eq!(body["error"]["retryable"], false);
        assert!(body["request_id"].is_string());
        assert_eq!(
            body["error"]["details"],
            json!({
                "field": field, "expected_type": "object", "received_type": "string"
            }),
            "{body}"
        );
    }
    client.cancel().await.expect("client disconnects");
    fixture.stop().await;
}

#[tokio::test]
async fn evidence_validation_explains_timestamp_and_reference_failures() {
    let fixture = fixture().await;
    let client = client(&fixture.base_url).await;
    for (observed_at, locator, field, reason) in [
        (
            "2026-07-19T06:00:00",
            Some("https://example.test/result"),
            "evidence.observed_at",
            "timestamp must include Z or an explicit UTC offset",
        ),
        (
            "2026-07-19T06:06:00Z",
            Some("https://example.test/result"),
            "evidence.observed_at",
            "evidence observation timestamp is too far in the future",
        ),
        (
            "2026-07-19T06:00:00Z",
            None,
            "evidence",
            "evidence requires a stable URI or SHA-256 content hash",
        ),
    ] {
        let result = call_tool(
            &client,
            "remindi_complete",
            json!({
                "remindi_id": "00000000-0000-0000-0000-000000000001", "expected_version": 1,
                "idempotency_key": "bad-evidence-details",
                "evidence": {"type": "artifact", "observed_at": observed_at,
                    "summary": "Verified the fixture", "reference_uri": locator}
            }),
        )
        .await;
        assert_eq!(result.is_error, Some(true));
        let body = result.structured_content.expect("structured error");
        assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
        assert_eq!(
            body["error"]["details"],
            json!({"field": field, "reason": reason})
        );
    }
    client.cancel().await.expect("client disconnects");
    fixture.stop().await;
}

#[tokio::test]
async fn incompatible_recurrence_reports_what_to_change() {
    let fixture = fixture().await;
    let client = client(&fixture.base_url).await;
    let result = call_tool(
        &client,
        "remindi_add",
        json!({
            "project_id": "nested-contract", "message": "Check recurrence validation",
            "idempotency_key": "bad-trigger-recurrence",
            "trigger": {"type": "after_elapsed", "after_seconds": 600},
            "recurrence": {"every_seconds": 600}
        }),
    )
    .await;
    assert_eq!(result.is_error, Some(true));
    let body = result.structured_content.expect("structured error");
    assert_eq!(body["error"]["code"], "VALIDATION_ERROR");
    assert_eq!(
        body["error"]["details"],
        json!({
            "field":"recurrence", "reason":"recurrence requires an interval trigger"
        })
    );
    client.cancel().await.expect("client disconnects");
    fixture.stop().await;
}

#[tokio::test]
async fn real_streamable_http_initializes_discovers_and_calls_exact_tools() {
    let fixture = fixture().await;
    let client = client(&fixture.base_url).await;
    let tools = client.list_all_tools().await.expect("tool discovery");
    assert_eq!(
        tools
            .iter()
            .map(|tool| tool.name.as_ref())
            .collect::<Vec<_>>(),
        TOOL_NAMES
    );

    let arguments = serde_json::from_value(json!({
        "project_id": "project-a",
        "message": "Verify real transport",
        "trigger": {"type": "next_session"},
        "session_id": "logical-session-a",
        "idempotency_key": "transport-add"
    }))
    .expect("arguments object");
    let added = client
        .call_tool(CallToolRequestParams::new("remindi_add").with_arguments(arguments))
        .await
        .expect("tool call");
    assert_eq!(added.is_error, Some(false));
    assert_eq!(
        added.structured_content.as_ref().expect("structured")["ok"],
        true
    );
    let remindi_id =
        added.structured_content.as_ref().expect("structured")["data"]["remindi"]["id"]
            .as_str()
            .expect("remindi id")
            .to_owned();

    let listed = client
        .call_tool(CallToolRequestParams::new("remindi_list"))
        .await
        .expect("list call");
    let listed_structured = listed.structured_content.as_ref().expect("structured");
    assert_eq!(
        listed_structured["data"]["items"][0]["source_session_id"],
        "logical-session-a"
    );
    assert_eq!(
        listed_structured["data"]["items"][0]["created_at"],
        "2026-07-19T06:00:00.000Z"
    );
    let listed_text: serde_json::Value = serde_json::from_str(
        &listed.content[0]
            .as_text()
            .expect("list text fallback")
            .text,
    )
    .expect("list fallback JSON");
    assert_eq!(&listed_text, listed_structured);

    let history_arguments =
        serde_json::from_value(json!({"remindi_id": remindi_id})).expect("history arguments");
    let history = client
        .call_tool(CallToolRequestParams::new("remindi_history").with_arguments(history_arguments))
        .await
        .expect("history call");
    let history_structured = history.structured_content.as_ref().expect("structured");
    assert_eq!(
        history_structured["data"]["events"][0]["occurred_at"],
        "2026-07-19T06:00:00.000Z"
    );
    let history_text: serde_json::Value = serde_json::from_str(
        &history.content[0]
            .as_text()
            .expect("history text fallback")
            .text,
    )
    .expect("history fallback JSON");
    assert_eq!(&history_text, history_structured);

    client.cancel().await.expect("client disconnects");
    fixture.stop().await;
}

#[tokio::test]
async fn auth_host_origin_and_credential_location_fail_safely() {
    let fixture = fixture().await;
    let url = format!("{}/mcp", fixture.base_url);
    let http = reqwest::Client::new();

    let missing = http
        .post(&url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("missing auth response");
    assert_eq!(missing.status(), reqwest::StatusCode::UNAUTHORIZED);
    assert!(missing.text().await.expect("bounded body").len() < 256);

    let wrong = http
        .post(&url)
        .bearer_auth("wrong-token")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("wrong auth response");
    assert_eq!(wrong.status(), reqwest::StatusCode::UNAUTHORIZED);

    let bad_host = http
        .post(&url)
        .bearer_auth(TOKEN)
        .header("host", "attacker.invalid")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("bad host response");
    assert_eq!(bad_host.status(), reqwest::StatusCode::BAD_REQUEST);

    let bad_origin = http
        .post(&url)
        .bearer_auth(TOKEN)
        .header("origin", "https://attacker.invalid")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("bad origin response");
    assert_eq!(bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let cookie = http
        .post(&url)
        .bearer_auth(TOKEN)
        .header("cookie", "token=forbidden")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("cookie response");
    assert_eq!(cookie.status(), reqwest::StatusCode::BAD_REQUEST);

    let query = http
        .post(format!("{url}?token=forbidden"))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("query response");
    assert_eq!(query.status(), reqwest::StatusCode::BAD_REQUEST);

    let oversized = http
        .post(&url)
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(vec![b'x'; 1024 * 1024 + 1])
        .send()
        .await
        .expect("oversized response");
    assert_eq!(oversized.status(), reqwest::StatusCode::PAYLOAD_TOO_LARGE);

    let non_exact_path = http
        .post(format!("{url}/other"))
        .bearer_auth(TOKEN)
        .send()
        .await
        .expect("non-exact path response");
    assert_eq!(non_exact_path.status(), reqwest::StatusCode::NOT_FOUND);
    fixture.stop().await;
}

#[tokio::test]
async fn stop_invalidates_sessions_restart_reinitializes_and_health_stays_live() {
    let fixture = fixture().await;
    let old_client = client(&fixture.base_url).await;
    assert!(fixture.workload.is_running());

    fixture.workload.stop().expect("workload stops");
    assert!(!fixture.workload.is_running());
    let http = reqwest::Client::new();
    let stopped = http
        .post(format!("{}/mcp", fixture.base_url))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("stopped response");
    assert_eq!(stopped.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        stopped
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    assert!(stopped.text().await.expect("bounded body").len() < 256);
    assert_eq!(
        http.get(format!("{}/health/live", fixture.base_url))
            .send()
            .await
            .expect("health response")
            .status(),
        reqwest::StatusCode::OK
    );
    assert!(old_client.list_all_tools().await.is_err());

    fixture.workload.restart().expect("workload restarts");
    assert!(fixture.workload.is_running());
    let new_client = client(&fixture.base_url).await;
    assert_eq!(
        new_client
            .list_all_tools()
            .await
            .expect("new session")
            .len(),
        8
    );
    new_client.cancel().await.expect("new client disconnects");
    fixture.stop().await;
}

#[tokio::test]
async fn transport_session_header_is_not_the_logical_session_identifier() {
    let fixture = fixture().await;
    let response = reqwest::Client::new()
        .post(format!("{}/mcp", fixture.base_url))
        .bearer_auth(TOKEN)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(INITIALIZE)
        .send()
        .await
        .expect("initialize response");
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let transport_session = response
        .headers()
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        .expect("transport session")
        .to_owned();
    assert_ne!(transport_session, "logical-session-a");
    fixture.stop().await;
}
