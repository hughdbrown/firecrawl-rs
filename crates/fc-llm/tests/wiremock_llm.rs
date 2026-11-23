//! The OpenAI-compatible clients against a wiremock LLM server: well-formed replies, malformed
//! replies, the repair path, the `response_format`-unsupported fallback, HTTP errors and
//! timeouts, and embeddings.
#![allow(
    clippy::unwrap_used,
    reason = "integration-test helpers fail the test on setup errors"
)]

use std::time::Duration;

use fc_llm::{
    ChatMessage, ChatRequest, Embeddings, EmbeddingsClient, Endpoint, EndpointRole, ExtractSpec,
    FinishReason, LlmClient, LlmError, LlmSettings, OpenAiClient, OpenAiEmbeddings, ResponseFormat,
    SourceDoc, extract, generate_structured, summarize,
};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Match, Mock, MockServer, Request, ResponseTemplate};

const UA: &str = "ferrocrawl-test";

fn endpoint(server: &MockServer, api_key: &str) -> Endpoint {
    Endpoint {
        role: EndpointRole::Default,
        base_url: format!("{}/v1", server.uri()),
        model: "test-model".into(),
        api_key: api_key.into(),
        zdr_asserted: false,
    }
}

fn client(server: &MockServer) -> OpenAiClient {
    OpenAiClient::new(&endpoint(server, ""), UA, Duration::from_secs(5)).unwrap()
}

/// A chat-completions body carrying `content`.
fn completion(content: &str) -> Value {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "test-model",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": content}}],
        "usage": {"prompt_tokens": 40, "completion_tokens": 9, "total_tokens": 49}
    })
}

fn ok(content: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(completion(content))
}

fn ask(text: &str) -> ChatRequest {
    ChatRequest {
        messages: vec![ChatMessage::system("rules"), ChatMessage::user(text)],
        max_output_tokens: Some(256),
        temperature: Some(0.0),
        ..ChatRequest::default()
    }
}

/// Matches requests whose JSON body does (or does not) carry `response_format`.
struct ResponseFormatIs(bool);

impl Match for ResponseFormatIs {
    fn matches(&self, request: &Request) -> bool {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        body.get("response_format").is_some() == self.0
    }
}

async fn bodies(server: &MockServer) -> Vec<Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|request| serde_json::from_slice(&request.body).unwrap())
        .collect()
}

fn ok_validator(value: Value) -> Result<Value, Vec<String>> {
    if value.get("answer").is_some_and(Value::is_i64) {
        Ok(value)
    } else {
        Err(vec!["/answer: an integer is required".into()])
    }
}

fn answer_schema() -> Value {
    json!({"type": "object", "properties": {"answer": {"type": "integer"}},
           "required": ["answer"]})
}

#[tokio::test]
async fn well_formed_chat_round_trip() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer sk-test"))
        .and(header("user-agent", UA))
        .respond_with(ok("Hello there."))
        .expect(1)
        .mount(&server)
        .await;
    let client =
        OpenAiClient::new(&endpoint(&server, "sk-test"), UA, Duration::from_secs(5)).unwrap();
    let mut request = ask("Say hello.");
    request.response_format = ResponseFormat::JsonSchema {
        name: "greeting".into(),
        schema: json!({"type": "object"}),
    };
    let response = client.chat(request).await.unwrap();
    assert_eq!(response.content, "Hello there.");
    assert_eq!(response.finish_reason, FinishReason::Stop);
    assert_eq!(response.usage.prompt_tokens, 40);
    assert_eq!(response.usage.completion_tokens, 9);
    assert_eq!(response.usage.calls, 1);
    assert!(!response.usage.estimated);
    assert_eq!(client.model(), "test-model");

    let sent = &bodies(&server).await[0];
    assert_eq!(sent["model"], "test-model");
    assert_eq!(sent["stream"], false);
    assert_eq!(sent["max_tokens"], 256);
    assert_eq!(sent["temperature"], 0.0);
    assert_eq!(
        sent["messages"],
        json!([{"role": "system", "content": "rules"}, {"role": "user", "content": "Say hello."}])
    );
    assert_eq!(
        sent["response_format"],
        json!({"type": "json_schema",
               "json_schema": {"name": "greeting", "schema": {"type": "object"}, "strict": false}})
    );
}

#[tokio::test]
async fn no_api_key_means_no_authorization_header_and_missing_usage_is_estimated() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"finish_reason": "length", "message": {
                "content": [{"type": "text", "text": "part one, "}, {"type": "text", "text": "part two"}]}}]
        })))
        .mount(&server)
        .await;
    let response = client(&server).chat(ask("hello")).await.unwrap();
    assert_eq!(response.content, "part one, part two");
    assert_eq!(response.finish_reason, FinishReason::Length);
    assert!(response.usage.estimated);
    assert!(response.usage.prompt_tokens > 0 && response.usage.completion_tokens > 0);
    let request = &server.received_requests().await.unwrap()[0];
    assert!(request.headers.get("authorization").is_none());
}

#[tokio::test]
async fn malformed_endpoint_replies_are_errors_not_panics() {
    let cases: Vec<(&str, ResponseTemplate)> = vec![
        (
            "not json",
            ResponseTemplate::new(200).set_body_string("<html>gateway</html>"),
        ),
        ("empty body", ResponseTemplate::new(200)),
        (
            "no choices",
            ResponseTemplate::new(200).set_body_json(json!({"object": "chat.completion"})),
        ),
        (
            "empty choices",
            ResponseTemplate::new(200).set_body_json(json!({"choices": []})),
        ),
        (
            "no message",
            ResponseTemplate::new(200).set_body_json(json!({"choices": [{"index": 0}]})),
        ),
        (
            "content of the wrong type",
            ResponseTemplate::new(200)
                .set_body_json(json!({"choices": [{"message": {"content": 7}}]})),
        ),
        (
            "error with a success status",
            ResponseTemplate::new(200)
                .set_body_json(json!({"error": {"message": "model not loaded"}})),
        ),
        (
            "a JSON scalar",
            ResponseTemplate::new(200).set_body_json(json!("ok")),
        ),
    ];
    for (name, template) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(template)
            .mount(&server)
            .await;
        let error = client(&server).chat(ask("hello")).await.unwrap_err();
        assert!(
            matches!(error, LlmError::MalformedResponse(_)),
            "{name}: {error:?}"
        );
        assert!(!error.retryable(), "{name}");
    }
}

#[tokio::test]
async fn null_content_is_an_empty_reply() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"choices": [{"finish_reason": "stop", "message": {"content": null}}]}),
        ))
        .mount(&server)
        .await;
    assert_eq!(
        client(&server).chat(ask("hello")).await.unwrap().content,
        ""
    );
    // The text operations turn an empty reply into an error instead of an empty result.
    let error = summarize(&client(&server), "Some page.", &LlmSettings::default())
        .await
        .unwrap_err();
    assert!(matches!(error, LlmError::NonConforming { .. }));
}

#[tokio::test]
async fn malformed_model_output_is_repaired_over_http() {
    let server = MockServer::start().await;
    // First reply: prose instead of JSON. Second: JSON of the wrong shape. Third: correct.
    for reply in ["Sure! The answer is forty-two.", "{\"answer\": \"42\"}"] {
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ok(reply))
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ok("```json\n{\"answer\": 42}\n```"))
        .mount(&server)
        .await;
    let settings = LlmSettings {
        max_repair_attempts: 2,
        ..LlmSettings::default()
    };
    let result = generate_structured(
        &client(&server),
        vec![ChatMessage::user("What is 6 x 7?")],
        "answer",
        &answer_schema(),
        &settings,
        &ok_validator,
    )
    .await
    .unwrap();
    assert_eq!(result.value, json!({"answer": 42}));
    assert_eq!(result.repairs, 2);
    assert_eq!(result.usage.calls, 3);
    assert_eq!(result.usage.prompt_tokens, 120);

    let sent = bodies(&server).await;
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[0]["messages"].as_array().unwrap().len(), 1);
    let second = sent[1]["messages"].as_array().unwrap();
    assert_eq!(second.len(), 3);
    assert_eq!(
        second[1],
        json!({"role": "assistant", "content": "Sure! The answer is forty-two."})
    );
    assert!(
        second[2]["content"]
            .as_str()
            .unwrap()
            .contains("did not contain a JSON")
    );
    let third = sent[2]["messages"].as_array().unwrap();
    assert_eq!(third.len(), 5);
    assert!(
        third[4]["content"]
            .as_str()
            .unwrap()
            .contains("/answer: an integer is required")
    );
}

#[tokio::test]
async fn output_that_stays_malformed_exhausts_the_repair_budget() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ok("{\"answer\": "))
        .mount(&server)
        .await;
    let error = generate_structured(
        &client(&server),
        vec![ChatMessage::user("What is 6 x 7?")],
        "answer",
        &answer_schema(),
        &LlmSettings::default(),
        &ok_validator,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, LlmError::NonConforming { attempts: 2, .. }),
        "{error:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn response_format_unsupported_falls_back_to_prompt_constraints() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(ResponseFormatIs(true))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "Unsupported parameter: 'response_format' of type 'json_schema'",
                      "type": "invalid_request_error"}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(ResponseFormatIs(false))
        .respond_with(ok("{\"answer\": 42}"))
        .mount(&server)
        .await;
    let client = client(&server);
    assert!(client.supports_json_schema());
    let settings = LlmSettings {
        max_repair_attempts: 0,
        ..LlmSettings::default()
    };
    let schema = answer_schema();
    let run = || {
        generate_structured(
            &client,
            vec![ChatMessage::user("What is 6 x 7?")],
            "answer",
            &schema,
            &settings,
            &ok_validator,
        )
    };
    let result = run().await.unwrap();
    assert_eq!(result.value, json!({"answer": 42}));
    assert_eq!(result.repairs, 0, "the fallback is not a repair");
    assert_eq!(
        result.usage.calls, 1,
        "only the successful call produced tokens"
    );
    // The endpoint named the field, so the client remembers and stops offering it.
    assert!(!client.supports_json_schema());
    run().await.unwrap();
    let sent = bodies(&server).await;
    let with_format: Vec<bool> = sent
        .iter()
        .map(|b| b.get("response_format").is_some())
        .collect();
    assert_eq!(with_format, vec![true, false, false]);
}

#[tokio::test]
async fn a_rejection_that_names_the_format_is_recognised_whatever_the_status() {
    // Observed on an Ollama MLX model: HTTP 501 "structured output is unavailable". Some
    // servers use 500 for the same thing.
    for status in [501, 500] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(ResponseFormatIs(true))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                "error": {"message": "structured output is unavailable", "type": "api_error"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(ResponseFormatIs(false))
            .respond_with(ok("{\"answer\": 42}"))
            .mount(&server)
            .await;
        let client = client(&server);
        let result = generate_structured(
            &client,
            vec![ChatMessage::user("What is 6 x 7?")],
            "answer",
            &answer_schema(),
            &LlmSettings::default(),
            &ok_validator,
        )
        .await
        .unwrap();
        assert_eq!(result.value, json!({"answer": 42}), "{status}");
        assert!(!client.supports_json_schema(), "{status}");
    }
}

#[tokio::test]
async fn an_unexplained_400_is_retried_once_without_the_format_and_not_remembered() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(400).set_body_string("context length exceeded"))
        .mount(&server)
        .await;
    let client = client(&server);
    let error = generate_structured(
        &client,
        vec![ChatMessage::user("What is 6 x 7?")],
        "answer",
        &answer_schema(),
        &LlmSettings::default(),
        &ok_validator,
    )
    .await
    .unwrap_err();
    // The retry without the format hits the same 400, which is then reported as it is.
    assert_eq!(
        error,
        LlmError::Http {
            status: 400,
            message: "context length exceeded".into()
        }
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    assert!(
        client.supports_json_schema(),
        "an unrelated 400 must not disable the format"
    );
}

#[tokio::test]
async fn http_errors_are_classified() {
    let cases = [
        (
            500,
            json!({"error": {"message": "model crashed"}}),
            "model crashed",
            true,
        ),
        (
            503,
            json!({"error": "loading model"}),
            "loading model",
            true,
        ),
        (
            429,
            json!({"error": {"message": "slow down"}}),
            "slow down",
            true,
        ),
        (
            401,
            json!({"error": {"message": "bad key"}}),
            "bad key",
            false,
        ),
        (
            404,
            json!({"error": {"message": "model 'x' not found"}}),
            "model 'x' not found",
            false,
        ),
    ];
    for (status, body, message, retryable) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(&server)
            .await;
        let error = client(&server).chat(ask("hello")).await.unwrap_err();
        assert_eq!(
            error,
            LlmError::Http {
                status,
                message: message.into()
            }
        );
        assert_eq!(error.retryable(), retryable, "{status}");
    }
    // A long non-JSON error page is truncated, not echoed whole.
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(502).set_body_string("x".repeat(5000)))
        .mount(&server)
        .await;
    let LlmError::Http { message, .. } = client(&server).chat(ask("hello")).await.unwrap_err()
    else {
        panic!("expected an HTTP error");
    };
    assert!(message.chars().count() < 250);
}

#[tokio::test]
async fn timeouts_and_refused_connections_are_distinct_and_retryable() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ok("late").set_delay(Duration::from_secs(5)))
        .mount(&server)
        .await;
    let impatient =
        OpenAiClient::new(&endpoint(&server, ""), UA, Duration::from_millis(200)).unwrap();
    let error = impatient.chat(ask("hello")).await.unwrap_err();
    assert!(matches!(error, LlmError::Timeout(_)), "{error:?}");
    assert!(error.retryable());

    // Nothing listens on a port that was bound and released.
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let mut dead = endpoint(&server, "");
    dead.base_url = format!("http://127.0.0.1:{port}/v1");
    let error = OpenAiClient::new(&dead, UA, Duration::from_secs(2))
        .unwrap()
        .chat(ask("hello"))
        .await
        .unwrap_err();
    assert!(matches!(error, LlmError::Unavailable(_)), "{error:?}");
    assert!(error.retryable());
    assert!(
        !error.to_string().contains("127.0.0.1"),
        "no endpoint URL in the message: {error}"
    );
}

#[tokio::test]
async fn clients_require_a_model_and_a_valid_base_url() {
    let server = MockServer::start().await;
    let mut no_model = endpoint(&server, "");
    no_model.model = "  ".into();
    assert!(matches!(
        OpenAiClient::new(&no_model, UA, Duration::from_secs(1)),
        Err(LlmError::Disabled(_))
    ));
    let mut bad_url = endpoint(&server, "");
    bad_url.base_url = "not a url".into();
    assert!(matches!(
        OpenAiEmbeddings::new(&bad_url, UA, Duration::from_secs(1)),
        Err(LlmError::Config(_))
    ));
}

#[tokio::test]
async fn extraction_end_to_end_over_http() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ok(
            "{\"data\": {\"title\": \"Fixture Page\", \"tags\": [\"a\", \"b\"]}, \"confidence\": 0.8}",
        ))
        .mount(&server)
        .await;
    let schema = json!({
        "type": "object",
        "required": ["title", "author"],
        "properties": {"title": {"type": "string"}, "author": {"type": "string"},
                       "tags": {"type": "array", "items": {"type": "string"}}}
    });
    let out = extract(
        &client(&server),
        &[SourceDoc {
            url: Some("https://fixture.example/page"),
            content: "# Fixture Page\n\nTagged a and b.",
        }],
        &ExtractSpec {
            prompt: None,
            schema: Some(&schema),
            show_sources: true,
        },
        &LlmSettings::default(),
    )
    .await
    .unwrap();
    assert_eq!(
        out.data,
        json!({"title": "Fixture Page", "tags": ["a", "b"]})
    );
    assert!(out.partial && !out.valid, "`author` is required and absent");
    assert!(out.warnings.iter().any(|w| w.contains("`/author`")));
    assert_eq!(out.usage.total_tokens(), 49);
    assert_eq!(
        out.sources.unwrap()["/title"],
        json!(["https://fixture.example/page"])
    );

    // The page travels in the user message, inside the untrusted-data markers.
    let sent = &bodies(&server).await[0];
    let system = sent["messages"][0]["content"].as_str().unwrap();
    let user = sent["messages"][1]["content"].as_str().unwrap();
    assert!(!system.contains("Tagged a and b."));
    let begin = user.find("<<<UNTRUSTED_CONTENT_BEGIN ").unwrap();
    let end = user.find("<<<UNTRUSTED_CONTENT_END ").unwrap();
    assert!(begin < user.find("Tagged a and b.").unwrap());
    assert!(user.find("Tagged a and b.").unwrap() < end);
}

#[tokio::test]
async fn a_schema_ref_to_a_remote_url_is_never_fetched() {
    // The schema points at this server. If anything fetched it, the server would see a request.
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "object"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .respond_with(ok("{}"))
        .mount(&server)
        .await;
    for schema in [
        json!({"$ref": format!("{}/schema.json", server.uri())}),
        json!({"type": "object", "properties": {"a": {"$ref": format!("{}/defs.json#/a", server.uri())}}}),
        json!({"$schema": format!("{}/meta.json", server.uri()), "type": "object"}),
    ] {
        let error = extract(
            &client(&server),
            &[SourceDoc {
                url: None,
                content: "content",
            }],
            &ExtractSpec {
                schema: Some(&schema),
                ..ExtractSpec::default()
            },
            &LlmSettings::default(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, LlmError::InvalidSchema(_)),
            "{schema}: {error:?}"
        );
    }
    assert!(
        server.received_requests().await.unwrap().is_empty(),
        "no schema fetch and no model call may happen"
    );
}

#[tokio::test]
async fn embeddings_round_trip_in_input_order() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/embeddings"))
        .and(header("authorization", "Bearer sk-embed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "object": "list",
            // Deliberately out of order: `index` decides.
            "data": [{"index": 1, "embedding": [0.0, 1.0]}, {"index": 0, "embedding": [1.0, 0.0]}],
            "usage": {"prompt_tokens": 6, "total_tokens": 6}
        })))
        .expect(1)
        .mount(&server)
        .await;
    let mut embeddings_endpoint = endpoint(&server, "sk-embed");
    embeddings_endpoint.role = EndpointRole::Embeddings;
    embeddings_endpoint.model = "embed-model".into();
    let client = OpenAiEmbeddings::new(&embeddings_endpoint, UA, Duration::from_secs(5)).unwrap();
    let inputs = vec!["first".to_string(), "second".to_string()];
    let Embeddings { vectors, usage } = client.embed(&inputs).await.unwrap();
    assert_eq!(vectors, vec![vec![1.0, 0.0], vec![0.0, 1.0]]);
    assert_eq!(usage.prompt_tokens, 6);
    assert_eq!(usage.calls, 1);
    assert!(!usage.estimated);
    assert_eq!(client.model(), "embed-model");
    let sent = &bodies(&server).await[0];
    assert_eq!(
        sent,
        &json!({"model": "embed-model", "input": ["first", "second"]})
    );
    // No inputs: no request.
    assert!(client.embed(&[]).await.unwrap().vectors.is_empty());
}

#[tokio::test]
async fn malformed_embeddings_replies_are_errors() {
    let cases = [
        (
            "wrong count",
            json!({"data": [{"index": 0, "embedding": [1.0]}]}),
        ),
        ("no data", json!({"object": "list"})),
        (
            "not a vector",
            json!({"data": [{"embedding": "x"}, {"embedding": [1.0]}]}),
        ),
        (
            "empty vector",
            json!({"data": [{"embedding": []}, {"embedding": [1.0]}]}),
        ),
        (
            "mixed dimensions",
            json!({"data": [{"embedding": [1.0]}, {"embedding": [1.0, 2.0]}]}),
        ),
        (
            "repeated index",
            json!({"data": [{"index": 0, "embedding": [1.0]}, {"index": 0, "embedding": [2.0]}]}),
        ),
        (
            "index out of range",
            json!({"data": [{"index": 0, "embedding": [1.0]}, {"index": 9, "embedding": [2.0]}]}),
        ),
    ];
    for (name, body) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let client =
            OpenAiEmbeddings::new(&endpoint(&server, ""), UA, Duration::from_secs(5)).unwrap();
        let error = client
            .embed(&["a".to_string(), "b".to_string()])
            .await
            .unwrap_err();
        assert!(
            matches!(error, LlmError::MalformedResponse(_)),
            "{name}: {error:?}"
        );
    }
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
        .mount(&server)
        .await;
    let client = OpenAiEmbeddings::new(&endpoint(&server, ""), UA, Duration::from_secs(5)).unwrap();
    assert!(matches!(
        client.embed(&["a".to_string()]).await,
        Err(LlmError::Http { status: 500, .. })
    ));
}
