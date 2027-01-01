//! Shared SSE request/event driver for provider adapters.
//!
//! It owns the HTTP POST framing, the event loop, cancellation, and stream
//! termination policy. Adapters supply their JSON body, extra request headers,
//! and wire-format accumulator; decoding, usage, and provider-error parsing
//! stay adapter-owned.

use anyhow::anyhow;
use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::header::{HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Response, StatusCode};
use serde_json::Value;

use crate::provider::{describe_stream_error, StreamError, StreamEvent};

/// Request parameters for one SSE call; the adapter owns the body shape and
/// any headers beyond the common bearer/JSON/SSE set.
pub(crate) struct SseRequest<'a> {
    pub client: &'a reqwest::Client,
    pub endpoint: &'a str,
    pub api_key: &'a str,
    pub body: &'a Value,
    pub extra_headers: Vec<(&'a str, String)>,
}

/// Turns SSE message frames into [`StreamEvent`]s for one wire format.
pub(crate) trait SseAccumulator {
    fn push_message(&mut self, event: &str, data: &str) -> anyhow::Result<Vec<StreamEvent>>;
}

fn check_response(response: Response) -> Result<Response, Box<StreamError>> {
    if response.status() != StatusCode::OK {
        return Err(Box::new(StreamError::InvalidStatusCode(
            response.status(),
            response,
        )));
    }
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static(""));
    let is_event_stream = content_type
        .to_str()
        .ok()
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value.eq_ignore_ascii_case("text/event-stream"));
    if is_event_stream {
        Ok(response)
    } else {
        Err(Box::new(StreamError::InvalidContentType(
            content_type,
            response,
        )))
    }
}

async fn send_stream_error(
    tx: &tokio::sync::mpsc::Sender<anyhow::Result<StreamEvent>>,
    error: StreamError,
) {
    let message = describe_stream_error(error).await;
    let _ = tx.send(Err(anyhow!(message))).await;
}

pub(crate) async fn drive<A: SseAccumulator>(
    request: SseRequest<'_>,
    accumulator: &mut A,
    tx: tokio::sync::mpsc::Sender<anyhow::Result<StreamEvent>>,
    cancel: tokio_util::sync::CancellationToken,
) -> anyhow::Result<()> {
    let mut builder = request
        .client
        .post(request.endpoint)
        .header(AUTHORIZATION, format!("Bearer {}", request.api_key))
        .header(CONTENT_TYPE, "application/json")
        .header(ACCEPT, "text/event-stream");
    for (name, value) in request.extra_headers {
        builder = builder.header(name, value);
    }

    let response_future = builder.json(request.body).send();
    tokio::pin!(response_future);
    let response = tokio::select! {
        _ = cancel.cancelled() => return Ok(()),
        response = &mut response_future => match response {
            Ok(response) => response,
            Err(error) => {
                send_stream_error(&tx, StreamError::Transport(error)).await;
                return Ok(());
            }
        }
    };
    let response = match check_response(response) {
        Ok(response) => response,
        Err(error) => {
            send_stream_error(&tx, *error).await;
            return Ok(());
        }
    };

    let mut source = response.bytes_stream().eventsource();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            event = source.next() => {
                match event {
                    None => {
                        send_stream_error(&tx, StreamError::StreamEnded).await;
                        return Ok(());
                    }
                    Some(Ok(message)) => {
                        match accumulator.push_message(&message.event, &message.data) {
                            Ok(events) => {
                                let mut done = false;
                                for event in events {
                                    done |= matches!(event, StreamEvent::Done);
                                    if tx.send(Ok(event)).await.is_err() {
                                        return Ok(());
                                    }
                                }
                                if done {
                                    return Ok(());
                                }
                            }
                            Err(error) => {
                                let _ = tx.send(Err(error)).await;
                                return Ok(());
                            }
                        }
                    }
                    Some(Err(error)) => {
                        let error = match error {
                            eventsource_stream::EventStreamError::Transport(error) => {
                                StreamError::Transport(error)
                            }
                            error => StreamError::Other(error.to_string()),
                        };
                        send_stream_error(&tx, error).await;
                        return Ok(());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{ProviderConfig, WireFormat};
    use crate::provider::chat::ChatProvider;
    use crate::provider::responses::ResponsesProvider;
    use crate::provider::{ChatMessage, Provider, ProviderRequest, Role, StreamEvent};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    async fn spawn_sse_fixture(
        status: &'static str,
        content_type: &'static str,
        body: String,
        hold_open: bool,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            let (headers_end, content_length) = loop {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "client closed before sending request headers");
                request.extend_from_slice(&buf[..n]);
                if let Some(pos) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    let end = pos + 4;
                    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    let content_length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    break (end, content_length);
                }
            };
            while request.len() < headers_end + content_length {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0, "client closed before sending request body");
                request.extend_from_slice(&buf[..n]);
            }
            let request_text = String::from_utf8(request).unwrap();
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nConnection: close\r\n\r\n"
            );
            socket.write_all(head.as_bytes()).await.unwrap();
            socket.write_all(body.as_bytes()).await.unwrap();
            socket.flush().await.unwrap();
            if hold_open {
                std::future::pending::<()>().await;
            }
            let _ = socket.shutdown().await;
            request_text
        });
        (format!("http://{addr}"), handle)
    }

    fn provider_config(
        base_url: &str,
        wire_format: WireFormat,
        name: &str,
        env_name: &str,
    ) -> ProviderConfig {
        std::env::set_var(env_name, "fixture-secret");
        ProviderConfig {
            name: name.to_string(),
            base_url: base_url.to_string(),
            model: "fixture-model".to_string(),
            wire_format,
            api_key_env: env_name.to_string(),
            ..Default::default()
        }
    }

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: String::new(),
            system: "sys".to_string(),
            messages: vec![ChatMessage::text(Role::User, "hi")],
            tools: Vec::new(),
            reasoning_effort: crate::config::ReasoningEffort::Auto,
        }
    }

    async fn collect_stream(
        provider: Arc<dyn Provider>,
        cancel: CancellationToken,
    ) -> (Vec<StreamEvent>, Vec<String>) {
        collect_stream_for(provider, request(), cancel).await
    }

    async fn collect_stream_for(
        provider: Arc<dyn Provider>,
        request: ProviderRequest,
        cancel: CancellationToken,
    ) -> (Vec<StreamEvent>, Vec<String>) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let handle = tokio::spawn(async move { provider.stream(request, tx, cancel).await });
        let mut events = Vec::new();
        let mut errors = Vec::new();
        while let Some(item) = rx.recv().await {
            match item {
                Ok(event) => events.push(event),
                Err(error) => errors.push(error.to_string()),
            }
        }
        let result = handle.await.unwrap();
        assert!(result.is_ok(), "stream returned error: {result:?}");
        (events, errors)
    }

    #[tokio::test]
    async fn chat_provider_streams_fixture_and_preserves_wire_request() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: [DONE]\n\n",
        )
        .to_string();
        let (base_url, server) =
            spawn_sse_fixture("200 OK", "text/event-stream", body, false).await;
        let config = provider_config(
            &base_url,
            WireFormat::Chat,
            "opencode-go",
            "BROKK_TEST_SSE_CHAT_KEY",
        );
        let provider: Arc<dyn Provider> =
            Arc::new(ChatProvider::new(&config, "session-1").unwrap());

        let (events, errors) = collect_stream(provider, CancellationToken::new()).await;

        std::env::remove_var("BROKK_TEST_SSE_CHAT_KEY");
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".to_string()),
                StreamEvent::TextDelta("lo".to_string()),
                StreamEvent::Done,
            ]
        );
        let request_text = server.await.unwrap();
        let lower = request_text.to_ascii_lowercase();
        assert!(lower.starts_with("post /v1/chat/completions http/1.1"));
        assert!(lower.contains("authorization: bearer fixture-secret"));
        assert!(lower.contains("content-type: application/json"));
        assert!(lower.contains("accept: text/event-stream"));
        assert!(lower.contains("x-opencode-session: session-1"));
        let body_text = request_text.split("\r\n\r\n").nth(1).unwrap();
        let body: serde_json::Value = serde_json::from_str(body_text).unwrap();
        assert_eq!(body["model"], "fixture-model");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][1]["role"], "user");
    }

    #[tokio::test]
    async fn responses_provider_streams_named_fixture_events_and_preserves_wire_request() {
        let body = concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\n",
            "event: response.output_text.delta\n",
            "data: {\"delta\":\"lo\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":3,\"output_tokens\":4}}}\n\n",
        )
        .to_string();
        let (base_url, server) =
            spawn_sse_fixture("200 OK", "text/event-stream", body, false).await;
        let config = provider_config(
            &base_url,
            WireFormat::Responses,
            "github-copilot",
            "BROKK_TEST_SSE_RESPONSES_KEY",
        );
        let provider: Arc<dyn Provider> = Arc::new(ResponsesProvider::new(&config).unwrap());

        let (events, errors) = collect_stream(provider, CancellationToken::new()).await;

        std::env::remove_var("BROKK_TEST_SSE_RESPONSES_KEY");
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta("Hel".to_string()),
                StreamEvent::TextDelta("lo".to_string()),
                StreamEvent::Usage(crate::provider::Usage {
                    input_tokens: 3,
                    output_tokens: 4,
                    cached_tokens: None,
                }),
                StreamEvent::Done,
            ]
        );
        let request_text = server.await.unwrap();
        let lower = request_text.to_ascii_lowercase();
        assert!(lower.starts_with("post /responses http/1.1"));
        assert!(lower.contains("authorization: bearer fixture-secret"));
        assert!(lower.contains("copilot-integration-id:"));
        assert!(lower.contains("editor-version:"));
        assert!(lower.contains("x-initiator: user"));
        let body_text = request_text.split("\r\n\r\n").nth(1).unwrap();
        let body: serde_json::Value = serde_json::from_str(body_text).unwrap();
        assert_eq!(body["model"], "fixture-model");
        assert_eq!(body["instructions"], "sys");
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["input"][0]["role"], "user");
        assert!(body.get("reasoning").is_none());
    }

    #[tokio::test]
    async fn copilot_responses_preset_sends_reasoning_effort_body() {
        let body = "event: response.completed\n\
                    data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n"
            .to_string();
        let (base_url, server) =
            spawn_sse_fixture("200 OK", "text/event-stream", body, false).await;
        let config = provider_config(
            &base_url,
            WireFormat::Responses,
            "github-copilot",
            "BROKK_TEST_SSE_COPILOT_EFFORT_KEY",
        );
        let provider: Arc<dyn Provider> = Arc::new(ResponsesProvider::new(&config).unwrap());
        let mut request = request();
        request.reasoning_effort = crate::config::ReasoningEffort::High;

        let (events, errors) =
            collect_stream_for(provider, request, CancellationToken::new()).await;

        std::env::remove_var("BROKK_TEST_SSE_COPILOT_EFFORT_KEY");
        assert!(errors.is_empty(), "unexpected errors: {errors:?}");
        assert_eq!(events.last(), Some(&StreamEvent::Done));
        let request_text = server.await.unwrap();
        let body_text = request_text.split("\r\n\r\n").nth(1).unwrap();
        let body: serde_json::Value = serde_json::from_str(body_text).unwrap();
        assert_eq!(body["reasoning"]["effort"], "high");
    }

    #[tokio::test]
    async fn stream_end_without_terminal_event_reports_error() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".to_string();
        let (base_url, _server) =
            spawn_sse_fixture("200 OK", "text/event-stream", body, false).await;
        let config = provider_config(
            &base_url,
            WireFormat::Chat,
            "openai",
            "BROKK_TEST_SSE_EOF_KEY",
        );
        let provider: Arc<dyn Provider> =
            Arc::new(ChatProvider::new(&config, "session-eof").unwrap());

        let (events, errors) = collect_stream(provider, CancellationToken::new()).await;

        std::env::remove_var("BROKK_TEST_SSE_EOF_KEY");
        assert_eq!(events, vec![StreamEvent::TextDelta("partial".to_string())]);
        assert_eq!(errors.len(), 1, "expected one error event: {errors:?}");
        assert!(
            errors[0].contains("stream ended unexpectedly"),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn cancellation_stops_stream_without_done() {
        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"partial\"}}]}\n\n".to_string();
        let (base_url, server) = spawn_sse_fixture("200 OK", "text/event-stream", body, true).await;
        let config = provider_config(
            &base_url,
            WireFormat::Chat,
            "openai",
            "BROKK_TEST_SSE_CANCEL_KEY",
        );
        let provider: Arc<dyn Provider> =
            Arc::new(ChatProvider::new(&config, "session-cancel").unwrap());
        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let cancel = CancellationToken::new();
        let handle = {
            let cancel = cancel.clone();
            tokio::spawn(async move { provider.stream(request(), tx, cancel).await })
        };

        let first = rx.recv().await.unwrap().unwrap();
        assert_eq!(first, StreamEvent::TextDelta("partial".to_string()));
        cancel.cancel();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("stream did not stop on cancel")
            .unwrap();
        assert!(result.is_ok());
        let mut remaining = Vec::new();
        while let Some(item) = rx.recv().await {
            remaining.push(item.unwrap());
        }
        assert!(
            remaining.is_empty(),
            "cancel must not emit more events: {remaining:?}"
        );
        server.abort();
        std::env::remove_var("BROKK_TEST_SSE_CANCEL_KEY");
    }

    #[tokio::test]
    async fn http_error_body_redacts_credentials_but_keeps_status() {
        let body =
            r#"{"error":{"message":"bad key sk-live-SECRET123456","api_key":"another-secret"}}"#
                .to_string();
        let (base_url, _server) =
            spawn_sse_fixture("401 Unauthorized", "application/json", body, false).await;
        let config = provider_config(
            &base_url,
            WireFormat::Responses,
            "openai",
            "BROKK_TEST_SSE_HTTP_REDACT_KEY",
        );
        let provider: Arc<dyn Provider> = Arc::new(ResponsesProvider::new(&config).unwrap());

        let (_events, errors) = collect_stream(provider, CancellationToken::new()).await;

        std::env::remove_var("BROKK_TEST_SSE_HTTP_REDACT_KEY");
        assert_eq!(errors.len(), 1, "expected one error event: {errors:?}");
        assert!(errors[0].contains("HTTP 401"), "{errors:?}");
        assert!(errors[0].contains("bad key"), "{errors:?}");
        assert!(!errors[0].contains("SECRET123456"), "{errors:?}");
        assert!(!errors[0].contains("another-secret"), "{errors:?}");
    }

    #[tokio::test]
    async fn http_error_response_becomes_stream_error_event() {
        let body = "invalid key".to_string();
        let (base_url, _server) =
            spawn_sse_fixture("401 Unauthorized", "application/json", body, false).await;
        let config = provider_config(
            &base_url,
            WireFormat::Responses,
            "openai",
            "BROKK_TEST_SSE_HTTP_ERROR_KEY",
        );
        let provider: Arc<dyn Provider> = Arc::new(ResponsesProvider::new(&config).unwrap());

        let (events, errors) = collect_stream(provider, CancellationToken::new()).await;

        std::env::remove_var("BROKK_TEST_SSE_HTTP_ERROR_KEY");
        assert!(events.is_empty());
        assert_eq!(errors.len(), 1, "expected one error event: {errors:?}");
        assert!(errors[0].contains("HTTP 401"), "{errors:?}");
        assert!(errors[0].contains("invalid key"), "{errors:?}");
    }
}
