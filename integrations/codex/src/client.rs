use crate::bridge::{Scan, Target, scan};
use rmcp::{
    ServiceExt,
    model::CallToolRequestParams,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};

pub async fn call(name: &str, args: Value) -> Result<Value, String> {
    let url = std::env::var("REMINDI_URL").map_err(|_| "missing REMINDI_URL")?;
    let mut config = StreamableHttpClientTransportConfig::with_uri(url);
    if let Ok(token) = std::env::var("REMINDI_API_TOKEN") {
        config.auth_header = Some(format!("Bearer {token}"));
    }
    let transport = StreamableHttpClientTransport::from_config(config);
    tokio::time::timeout(Duration::from_secs(5), async {
        let client = ().serve(transport).await.map_err(|_| "connection failed")?;
        let params = CallToolRequestParams::new(name.to_owned())
            .with_arguments(args.as_object().ok_or("invalid arguments")?.clone());
        let result = client
            .call_tool(params)
            .await
            .map_err(|_| "MCP request failed")?;
        let _ = client.cancel().await;
        let response = result
            .structured_content
            .ok_or("missing structured response")?;
        if response["ok"] != true || result.is_error == Some(true) {
            return Err(
                if response["error"]["code"]
                    .as_str()
                    .is_some_and(|code| code.eq_ignore_ascii_case("VERSION_CONFLICT"))
                {
                    "version_conflict"
                } else {
                    "request rejected"
                },
            );
        }
        Ok(response["data"].clone())
    })
    .await
    .map_err(|_| "MCP timeout".to_owned())?
    .map_err(str::to_owned)
}

pub async fn poll(target: &Target) -> Result<Scan, String> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut items = Vec::new();
    loop {
        let mut args = json!({"project_id":target.project,"limit":200,"states":["scheduled","due","overdue","snoozed"]});
        if let Some(c) = cursor.take() {
            args["cursor"] = Value::String(c);
        }
        let page = call("remindi_list", args).await?;
        items.extend(
            page["items"]
                .as_array()
                .ok_or("missing items")?
                .iter()
                .cloned(),
        );
        match page.get("next_cursor").ok_or("missing next cursor")? {
            Value::Null => break,
            Value::String(next) if seen.insert(next.clone()) => cursor = Some(next.clone()),
            _ => return Err("invalid or repeated cursor".into()),
        }
    }
    scan(
        target,
        &json!({"items":items}),
        chrono::Utc::now().timestamp_millis(),
    )
}
