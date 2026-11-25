//! The stdio transport against a scripted API: protocol edges first.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration tests fail on setup errors"
)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::{Client, Fake, settings};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;

fn cancelled(id: i64) -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}})
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
           "params": {"name": name, "arguments": arguments}})
}

#[tokio::test]
async fn versions_are_negotiated() {
    for (asked, want) in [
        ("2025-11-25", "2025-11-25"),
        ("2025-06-18", "2025-06-18"),
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        ("2099-01-01", "2025-11-25"),
        ("", "2025-11-25"),
    ] {
        let mut client = Client::start(&Arc::new(Fake::default()), settings());
        let result = client.initialize(asked).await;
        assert_eq!(result["protocolVersion"], want, "asked {asked}");
        assert_eq!(result["serverInfo"]["name"], "ferrocrawl");
        assert!(result["capabilities"]["tools"].is_object());
        assert!(
            result["instructions"]
                .as_str()
                .unwrap()
                .contains("untrusted")
        );
    }
}

#[tokio::test]
async fn ping_works_before_and_after_initialization_and_unknown_methods_are_errors() {
    let mut client = Client::start(&Arc::new(Fake::default()), settings());
    assert_eq!(
        client.request(1, "ping", json!({})).await["result"],
        json!({})
    );
    client.initialize("2025-06-18").await;
    assert_eq!(
        client.request(2, "ping", json!({})).await["result"],
        json!({})
    );
    for method in ["resources/list", "prompts/list", "server/discover", "nope"] {
        let reply = client.request(3, method, json!({})).await;
        assert_eq!(reply["error"]["code"], -32601, "{method}");
    }
    // Unknown notifications get no answer at all.
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/whatever"}))
        .await;
    client.silent().await;
}

#[tokio::test]
async fn bad_input_is_answered_and_the_server_goes_on() {
    let mut settings = settings();
    settings.max_message_bytes = 1000;
    let mut client = Client::start(&Arc::new(Fake::default()), settings);
    for (bytes, code) in [
        (b"{not json\n".to_vec(), -32700),
        (b"\xff\xfe\n".to_vec(), -32700),
        (b"42\n".to_vec(), -32600),
        (
            b"{\"jsonrpc\":\"2.0\",\"id\":null,\"method\":\"ping\"}\n".to_vec(),
            -32600,
        ),
        (
            b"{\"jsonrpc\":\"1.0\",\"id\":1,\"method\":\"ping\"}\n".to_vec(),
            -32600,
        ),
        (b"[]\n".to_vec(), -32600),
        (
            b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"}]\n".to_vec(),
            -32600,
        ),
    ] {
        client.raw(&bytes).await;
        let reply = client.next().await;
        assert_eq!(
            reply["error"]["code"],
            code,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        assert_eq!(reply["jsonrpc"], "2.0");
    }
    // Blank lines, and responses to requests that were never sent, are ignored.
    client
        .raw(b"\n  \r\n{\"jsonrpc\":\"2.0\",\"id\":9,\"result\":{}}\n")
        .await;
    client.silent().await;
    // An oversized message is skipped without being buffered.
    client.raw(&vec![b'x'; 300_000]).await;
    client.raw(b"\n").await;
    let reply = client.next().await;
    assert_eq!(reply["error"]["code"], -32600);
    assert!(
        reply["error"]["message"]
            .as_str()
            .unwrap()
            .contains("1000 bytes")
    );
    assert_eq!(
        client.request(5, "ping", json!({})).await["result"],
        json!({})
    );
}

#[tokio::test]
async fn batches_belong_to_one_protocol_version() {
    let mut client = Client::start(&Arc::new(Fake::default()), settings());
    client.initialize("2025-03-26").await;
    client
        .raw(b"[{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"ping\"},{\"jsonrpc\":\"2.0\",\"method\":\"n\"},{\"jsonrpc\":\"2.0\",\"id\":\"b\",\"method\":\"nope\"},7]\n")
        .await;
    let replies = client.next().await;
    let replies = replies.as_array().unwrap();
    assert_eq!(replies.len(), 3, "{replies:?}");
    assert!(
        replies
            .iter()
            .any(|r| r["id"] == 1 && r["result"] == json!({}))
    );
    assert!(
        replies
            .iter()
            .any(|r| r["id"] == "b" && r["error"]["code"] == -32601)
    );
}

#[tokio::test]
async fn every_listed_tool_is_hidden_until_its_endpoint_exists() {
    let fake = Arc::new(Fake::default());
    fake.on("OPTIONS /v2/scrape", 405, json!({}));
    fake.on("OPTIONS /v2/map", 405, json!({}));
    // An error that isn't "not implemented" doesn't hide a tool.
    fake.on(
        "OPTIONS /v2/search",
        503,
        json!({"success": false, "code": "SERVICE_UNAVAILABLE"}),
    );
    fake.on(
        "POST /v2/scrape",
        501,
        json!({"success": false, "code": "FEATURE_NOT_IMPLEMENTED", "error": "alexandria"}),
    );
    let mut client = Client::start(&fake, settings());
    client.initialize("2025-06-18").await;
    let names = |reply: &Value| -> Vec<String> {
        reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect()
    };
    let reply = client.request(1, "tools/list", json!({})).await;
    assert_eq!(
        names(&reply),
        ["firecrawl_scrape", "firecrawl_map", "firecrawl_search"]
    );
    // Known once, then remembered.
    let probes = fake.calls().len();
    client.request(2, "tools/list", json!({})).await;
    assert_eq!(fake.calls().len(), probes);
    let reply = client
        .request(3, "tools/list", json!({"cursor": "x"}))
        .await;
    assert_eq!(reply["error"]["code"], -32602);

    let mut all = settings();
    all.tools.hide_unavailable = false;
    all.tools.prefix = "local_".into();
    let mut client = Client::start(&fake, all);
    let reply = client.request(1, "tools/list", json!({})).await;
    let listed = names(&reply);
    assert_eq!(listed.len(), 34);
    assert!(listed.iter().all(|n| n.starts_with("local_")));
    // Hidden or not, a dead tool says what is wrong.
    let result = client
        .tool("local_firecrawl_agent", json!({"prompt": "p"}))
        .await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("FEATURE_NOT_IMPLEMENTED")
    );
    assert_eq!(result["structuredContent"]["error"]["retryable"], false);
    // Without the prefix the name is unknown.
    let reply = client
        .request(
            9,
            "tools/call",
            json!({"name": "firecrawl_scrape", "arguments": {"url": "x.test"}}),
        )
        .await;
    assert_eq!(reply["error"]["code"], -32602);
}

#[tokio::test]
async fn provider_tools_are_listed_only_when_the_capability_is_known() {
    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/scrape",
        200,
        json!({"success": true, "data": {"alexandria": [{"error": {"code": "unknown_capability", "message": "no"}}]}}),
    );
    let mut client = Client::start(&fake, settings());
    let reply = client.request(1, "tools/list", json!({})).await;
    assert_eq!(reply["result"]["tools"], json!([]));

    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/scrape",
        200,
        json!({"success": true, "data": {"alexandria": [{"error": {"code": "invalid_input", "message": "no"}}]}}),
    );
    let mut client = Client::start(&fake, settings());
    let reply = client.request(1, "tools/list", json!({})).await;
    let listed: Vec<&str> = reply["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        listed,
        [
            "alexandria_library_search",
            "alexandria_library_read",
            "firecrawl_save_skill",
            "people_company_search",
            "people_company_enrich",
            "jobs_search"
        ]
    );
}

#[tokio::test]
async fn bad_calls_are_told_apart() {
    let fake = Arc::new(Fake::default());
    let mut client = Client::start(&fake, settings());
    for params in [
        json!({"name": "nope", "arguments": {}}),
        json!({"name": 5}),
        json!({"name": "firecrawl_map", "arguments": [1]}),
        json!({}),
    ] {
        let reply = client.request(1, "tools/call", params.clone()).await;
        assert_eq!(reply["error"]["code"], -32602, "{params}");
    }
    // Arguments that don't fit the schema are the model's to correct: a tool error.
    let result = client
        .tool("firecrawl_map", json!({"url": "x.test", "limit": "many"}))
        .await;
    assert_eq!(result["isError"], true);
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("/limit")
    );
    for gone in ["firecrawl_extract", "firecrawl_research_search_github"] {
        let result = client.tool(gone, json!({})).await;
        assert_eq!(result["structuredContent"]["code"], "DEPRECATED_TOOL");
    }
    assert!(fake.calls().is_empty(), "{:?}", fake.calls());
}

#[tokio::test]
async fn slow_calls_do_not_hold_up_others_and_cancelled_ones_are_never_answered() {
    let fake = Arc::new(Fake::default());
    fake.hang("POST /v2/scrape");
    fake.on("POST /v2/map", 200, json!({"success": true, "links": []}));
    let mut client = Client::start(&fake, settings());
    client
        .send(call(1, "firecrawl_scrape", json!({"url": "x.test"})))
        .await;
    let result = client.tool("firecrawl_map", json!({"url": "x.test"})).await;
    assert_eq!(result["isError"], false);
    // The same ID can't be used twice at once.
    client
        .send(call(1, "firecrawl_map", json!({"url": "x.test"})))
        .await;
    assert_eq!(client.next().await["error"]["code"], -32600);
    // Cancelling an unknown request (also "1" is not 1) does nothing.
    client
        .send(json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": "1"}}))
        .await;
    client.send(cancelled(99)).await;
    client.send(cancelled(1)).await;
    client.silent().await;
    // The ID is free again.
    client
        .send(call(1, "firecrawl_map", json!({"url": "x.test"})))
        .await;
    assert_eq!(client.next().await["id"], 1);
}

#[tokio::test]
async fn calls_beyond_the_limit_wait_and_can_be_cancelled_while_waiting() {
    let fake = Arc::new(Fake::default());
    fake.hang("POST /v2/scrape");
    fake.on("POST /v2/map", 200, json!({"success": true, "links": []}));
    let mut settings = settings();
    settings.max_concurrent_calls = 1;
    let mut client = Client::start(&fake, settings);
    client
        .send(call(1, "firecrawl_scrape", json!({"url": "x.test"})))
        .await;
    client
        .send(call(2, "firecrawl_map", json!({"url": "x.test"})))
        .await;
    client.silent().await;
    assert_eq!(
        client.request(3, "ping", json!({})).await["result"],
        json!({})
    );
    client.send(cancelled(2)).await;
    client.silent().await;
    client
        .send(call(4, "firecrawl_map", json!({"url": "x.test"})))
        .await;
    client.send(cancelled(1)).await;
    assert_eq!(client.next().await["id"], 4);
    assert_eq!(fake.calls(), ["POST /v2/scrape", "POST /v2/map"]);
}

#[tokio::test]
async fn a_crawl_is_awaited_collected_and_reported() {
    let fake = Arc::new(Fake::default());
    fake.on(
        "POST /v2/crawl",
        200,
        json!({"success": true, "id": "j1", "url": "u"}),
    );
    let status = |state: &str, done: u32, extra: Value| {
        let mut body = json!({"success": true, "status": state, "completed": done, "total": 3,
            "creditsUsed": done, "expiresAt": "2030-01-01T00:00:00Z", "data": []});
        for (k, v) in extra.as_object().unwrap() {
            body[k] = v.clone();
        }
        body
    };
    fake.on("GET /v2/crawl/j1", 200, status("scraping", 0, json!({})));
    fake.on(
        "GET /v2/crawl/j1",
        429,
        json!({"success": false, "error": "slow down"}),
    );
    fake.on("GET /v2/crawl/j1", 200, status("scraping", 2, json!({})));
    fake.on("GET /v2/crawl/j1", 200, status("scraping", 2, json!({})));
    fake.on(
        "GET /v2/crawl/j1",
        200,
        status(
            "completed",
            3,
            json!({"data": [{"markdown": "a"}], "next": "http://wrong-host/v2/crawl/j1?skip=1"}),
        ),
    );
    fake.on(
        "GET /v2/crawl/j1?skip=1",
        200,
        // A cursor that repeats must not loop.
        status(
            "completed",
            3,
            json!({"data": [{"markdown": "b"}], "next": "http://wrong-host/v2/crawl/j1?skip=1"}),
        ),
    );
    let mut client = Client::start(&fake, settings());
    // 429 makes the poll wait; keep it short through Retry-After.
    {
        let mut answers = fake.answers.lock().unwrap();
        let queue = answers.get_mut("GET /v2/crawl/j1").unwrap();
        queue[1].retry_after = Some(Duration::from_millis(1));
    }
    client
        .send(json!({"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {
            "name": "firecrawl_crawl", "_meta": {"progressToken": "tok"},
            "arguments": {"url": "x.test", "limit": 3, "webhook": "https://h.test",
                "webhookHeaders": {"a": "b"}, "scrapeOptions": {"formats": ["markdown"], "includeTags": []}}}}))
        .await;
    let mut progress = Vec::new();
    let result = loop {
        let message = client.next().await;
        if message["method"] == "notifications/progress" {
            assert_eq!(message["params"]["progressToken"], "tok");
            assert_eq!(message["params"]["total"], 3.0);
            progress.push(message["params"]["progress"].as_f64().unwrap());
        } else {
            assert_eq!(message["id"], 5);
            break message["result"].clone();
        }
    };
    assert_eq!(progress, [0.0, 2.0, 3.0], "progress must increase");
    assert_eq!(result["isError"], false);
    let content = &result["structuredContent"];
    assert_eq!(content["status"], "completed");
    assert_eq!(content["id"], "j1");
    assert_eq!(
        content["data"],
        json!([{"markdown": "a"}, {"markdown": "b"}])
    );
    let body = fake.last("POST /v2/crawl").body;
    assert_eq!(
        body,
        json!({"url": "https://x.test", "limit": 3,
            "webhook": {"url": "https://h.test", "headers": {"a": "b"}},
            "scrapeOptions": {"formats": ["markdown"]}})
    );
}

#[tokio::test]
async fn cancelling_a_crawl_call_cancels_the_crawl() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/crawl", 200, json!({"success": true, "id": "j1"}));
    fake.on(
        "GET /v2/crawl/j1",
        200,
        json!({"success": true, "status": "scraping", "completed": 0, "total": 1}),
    );
    fake.on(
        "DELETE /v2/crawl/j1",
        200,
        json!({"success": true, "status": "cancelled"}),
    );
    let mut client = Client::start(&fake, settings());
    client
        .send(call(1, "firecrawl_crawl", json!({"url": "x.test"})))
        .await;
    while !fake.calls().contains(&"GET /v2/crawl/j1".to_string()) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    client.send(cancelled(1)).await;
    client.silent().await;
    assert!(fake.calls().contains(&"DELETE /v2/crawl/j1".to_string()));
}

#[tokio::test]
async fn a_crawl_that_fails_while_waiting_names_its_id() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/crawl", 200, json!({"success": true, "id": "j1"}));
    fake.on(
        "GET /v2/crawl/j1",
        500,
        json!({"success": false, "error": "boom"}),
    );
    let mut client = Client::start(&fake, settings());
    let result = client
        .tool("firecrawl_crawl", json!({"url": "x.test"}))
        .await;
    assert_eq!(result["isError"], true);
    let text = result["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("boom") && text.contains("j1"), "{text}");
}

#[tokio::test]
async fn closing_the_input_lets_running_calls_finish() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/map", 200, json!({"success": true, "links": []}));
    let mut client = Client::start(&fake, settings());
    // No trailing newline: still a message.
    client
        .raw(
            call(1, "firecrawl_map", json!({"url": "x.test"}))
                .to_string()
                .as_bytes(),
        )
        .await;
    client.close().await;
    assert_eq!(client.next().await["id"], 1);
}

#[tokio::test]
async fn shutdown_stops_at_once_and_cancels_crawls() {
    let fake = Arc::new(Fake::default());
    fake.on("POST /v2/crawl", 200, json!({"success": true, "id": "j1"}));
    fake.on(
        "GET /v2/crawl/j1",
        200,
        json!({"success": true, "status": "scraping"}),
    );
    fake.on("DELETE /v2/crawl/j1", 200, json!({"success": true}));
    let mut client = Client::start(&fake, settings());
    client
        .send(call(1, "firecrawl_crawl", json!({"url": "x.test"})))
        .await;
    while !fake.calls().contains(&"GET /v2/crawl/j1".to_string()) {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    client.shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), &mut client.server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(fake.calls().contains(&"DELETE /v2/crawl/j1".to_string()));
}

/// Both messages arrive at once, so nothing has run between them.
#[tokio::test]
async fn a_cancellation_right_behind_its_call_is_not_lost() {
    let fake = Arc::new(Fake::default());
    fake.hang("POST /v2/scrape");
    fake.on("POST /v2/map", 200, json!({"success": true, "links": []}));
    let mut client = Client::start(&fake, settings());
    let scrape = call(1, "firecrawl_scrape", json!({"url": "x.test"}));
    client
        .raw(format!("{scrape}\n{}\n", cancelled(1)).as_bytes())
        .await;
    client.silent().await;
    // The call is over: its ID is free.
    client
        .send(call(1, "firecrawl_map", json!({"url": "x.test"})))
        .await;
    let reply = client.next().await;
    assert_eq!(reply["result"]["isError"], false, "{reply}");
}

/// A client that stopped reading, with the pipe to it full.
#[tokio::test(start_paused = true)]
async fn a_client_that_does_not_read_can_not_keep_the_server_alive_or_fill_its_memory() {
    for line in ["nonsense", r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#] {
        let server = fc_mcp::McpServer::new(Arc::new(Fake::default()), settings());
        let (mut ours, theirs) = tokio::io::duplex(1024);
        let (output, _unread) = tokio::io::duplex(64);
        let shutdown = tokio_util::sync::CancellationToken::new();
        let task = tokio::spawn(fc_mcp::stdio::serve(
            server,
            tokio::io::BufReader::new(theirs),
            output,
            shutdown.clone(),
        ));
        let flood = async {
            for _ in 0..20_000 {
                ours.write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
            }
        };
        let taken = tokio::time::timeout(Duration::from_secs(5), flood).await;
        assert!(taken.is_err(), "the server took every `{line}`");
        shutdown.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(30), task).await;
        stopped.unwrap().unwrap().unwrap();
    }
}

/// The server has the request but its answer, with the job's ID, is still on its way.
#[tokio::test]
async fn cancelling_a_call_that_is_starting_a_job_cancels_the_job() {
    for (tool, start, job) in [
        ("firecrawl_crawl", "POST /v2/crawl", "/v2/crawl/j1"),
        ("firecrawl_agent", "POST /v2/agent", "/v2/agent/j1"),
    ] {
        let fake = Arc::new(Fake::default());
        fake.on(start, 200, json!({"success": true, "id": "j1"}));
        fake.on(&format!("DELETE {job}"), 200, json!({"success": true}));
        let go = fake.hold(start);
        let mut client = Client::start(&fake, settings());
        client
            .send(call(1, tool, json!({"url": "x.test", "prompt": "p"})))
            .await;
        fake.received(start).await;
        client.send(cancelled(1)).await;
        client.silent().await;
        go.notify_one();
        fake.received(&format!("DELETE {job}")).await;
        client.silent().await;
    }
}
