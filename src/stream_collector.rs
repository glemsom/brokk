//! Shared provider-stream consumption; see `docs/architecture/runtime.md` for the
//! contract.
//!
//! `cancelled_by_select` records whether the collect loop itself observed
//! cancellation before breaking, which determines whether a join timeout may
//! fill in a summary error.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::provider::{
    redact_credentials, Provider, ProviderRequest, StreamEvent, ToolCall, Usage,
};

const STREAM_CHANNEL_CAPACITY: usize = 64;
const CANCEL_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Live event consumer for an ordinary turn.
pub(crate) trait StreamSink: Send {
    fn text_delta(&mut self, delta: String);
    fn usage(&mut self, usage: Usage);
}

/// Which consumer is collecting the provider stream.
pub(crate) enum CollectorMode<'a> {
    Turn { sink: &'a mut dyn StreamSink },
    Summary,
}

/// How one provider round trip ended, before post-round bookkeeping.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RoundEnd {
    Completed,
    /// The user cancelled the turn.
    Interrupted,
    /// The round failed; `interrupted` distinguishes a failed cancellation
    /// timeout from an ordinary provider/stream failure.
    Failed {
        interrupted: bool,
        message: String,
    },
}

/// Everything observed while consuming one provider stream.
pub(crate) struct CollectedStream {
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub usage: Option<Usage>,
    pub refused: bool,
    /// Whether the provider emitted `StreamEvent::Done`.
    pub completed: bool,
    pub end: RoundEnd,
}

pub(crate) async fn collect_stream(
    provider: &Arc<dyn Provider>,
    request: ProviderRequest,
    cancel: &CancellationToken,
    mode: CollectorMode<'_>,
) -> CollectedStream {
    collect_stream_with_timeout(provider, request, cancel, mode, CANCEL_JOIN_TIMEOUT).await
}

async fn collect_stream_with_timeout(
    provider: &Arc<dyn Provider>,
    request: ProviderRequest,
    cancel: &CancellationToken,
    mut mode: CollectorMode<'_>,
    join_timeout: Duration,
) -> CollectedStream {
    let (stream_tx, mut stream_rx) =
        mpsc::channel::<anyhow::Result<StreamEvent>>(STREAM_CHANNEL_CAPACITY);
    let provider_for_task = provider.clone();
    let cancel_for_task = cancel.clone();
    let mut task = tokio::spawn(async move {
        provider_for_task
            .stream(request, stream_tx, cancel_for_task)
            .await
    });

    let mut text = String::new();
    let mut calls: Vec<ToolCall> = Vec::new();
    let mut usage: Option<Usage> = None;
    let mut refused = false;
    let mut completed = false;
    let mut cancelled_by_select = false;
    let mut stream_error: Option<anyhow::Error> = None;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                cancelled_by_select = true;
                break;
            }
            item = stream_rx.recv() => {
                match item {
                    None => break,
                    Some(Ok(StreamEvent::TextDelta(delta))) => {
                        text.push_str(&delta);
                        if let CollectorMode::Turn { sink } = &mut mode {
                            sink.text_delta(delta);
                        }
                    }
                    Some(Ok(StreamEvent::Refusal(_))) => refused = true,
                    Some(Ok(StreamEvent::ToolCall(call))) => calls.push(call),
                    Some(Ok(StreamEvent::Usage(reported))) => {
                        // Gateways may repeat cumulative usage per chunk; keep
                        // only the latest snapshot for this round.
                        usage = Some(reported);
                    }
                    Some(Ok(StreamEvent::Done)) => completed = true,
                    Some(Err(error)) => {
                        stream_error = Some(error);
                        break;
                    }
                }
            }
        }
    }

    let task_result = tokio::time::timeout(join_timeout, &mut task).await;
    if task_result.is_err() {
        task.abort();
    }
    // The stream may end (its sender drops) in the same tick the token fires.
    let cancelled = cancelled_by_select || cancel.is_cancelled();
    let end = match &mut mode {
        CollectorMode::Turn { .. } => classify_turn(task_result, stream_error, cancelled),
        CollectorMode::Summary => {
            classify_summary(task_result, stream_error, cancelled_by_select, cancelled)
        }
    };

    // Providers may repeat cumulative usage snapshots during a stream. Forward
    // only the final snapshot so consumers account for each round once.
    if let (CollectorMode::Turn { sink }, Some(usage)) = (&mut mode, usage) {
        sink.usage(usage);
    }

    CollectedStream {
        text,
        calls,
        usage,
        refused,
        completed,
        end,
    }
}

type RawTaskOutcome =
    Result<Result<anyhow::Result<()>, tokio::task::JoinError>, tokio::time::error::Elapsed>;

enum TaskResult {
    TimedOut,
    Completed,
    ProviderError(anyhow::Error),
    TaskFailed(tokio::task::JoinError),
}

fn task_result(outcome: RawTaskOutcome) -> TaskResult {
    match outcome {
        Err(_) => TaskResult::TimedOut,
        Ok(Ok(Ok(()))) => TaskResult::Completed,
        Ok(Ok(Err(error))) => TaskResult::ProviderError(error),
        Ok(Err(join_error)) => TaskResult::TaskFailed(join_error),
    }
}

fn classify_turn(
    task_outcome: RawTaskOutcome,
    stream_error: Option<anyhow::Error>,
    cancelled: bool,
) -> RoundEnd {
    let result = task_result(task_outcome);
    if !matches!(result, TaskResult::TimedOut) {
        if cancelled {
            return RoundEnd::Interrupted;
        }
        if let Some(error) = stream_error {
            return RoundEnd::Failed {
                interrupted: false,
                message: redact_credentials(&format!("provider stream error: {error:#}")),
            };
        }
    }
    match result {
        TaskResult::TimedOut => RoundEnd::Failed {
            interrupted: cancelled,
            message: "provider stream did not stop after cancellation".to_string(),
        },
        TaskResult::Completed => RoundEnd::Completed,
        TaskResult::ProviderError(error) => RoundEnd::Failed {
            interrupted: false,
            message: redact_credentials(&format!("provider error: {error:#}")),
        },
        TaskResult::TaskFailed(join_error) => RoundEnd::Failed {
            interrupted: false,
            message: redact_credentials(&format!("provider task failed: {join_error}")),
        },
    }
}

fn classify_summary(
    task_outcome: RawTaskOutcome,
    stream_error: Option<anyhow::Error>,
    cancelled_by_select: bool,
    cancelled: bool,
) -> RoundEnd {
    let error = match task_result(task_outcome) {
        TaskResult::TimedOut => {
            if stream_error.is_none() && !cancelled_by_select {
                Some("summary provider stream did not stop after cancellation".to_string())
            } else {
                stream_error.map(|error| format!("summary provider stream error: {error:#}"))
            }
        }
        TaskResult::TaskFailed(join_error) => {
            Some(format!("summary provider task failed: {join_error}"))
        }
        TaskResult::ProviderError(error) => Some(format!("summary provider error: {error:#}")),
        TaskResult::Completed => {
            stream_error.map(|error| format!("summary provider stream error: {error:#}"))
        }
    };
    match (cancelled, error) {
        (true, Some(message)) => RoundEnd::Failed {
            interrupted: true,
            message: redact_credentials(&message),
        },
        (true, None) => RoundEnd::Interrupted,
        (false, Some(message)) => RoundEnd::Failed {
            interrupted: false,
            message: redact_credentials(&message),
        },
        (false, None) => RoundEnd::Completed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ChatMessage, Role};
    use anyhow::anyhow;

    enum Script {
        Events(Vec<StreamEvent>),
        StreamError(&'static str),
        StreamErrorThenHang(&'static str),
        ReturnError(&'static str),
        HangPastCancel(Vec<StreamEvent>),
        WaitForCancel,
        Panic,
    }

    struct MockProvider {
        script: std::sync::Mutex<Option<Script>>,
    }

    #[async_trait::async_trait]
    impl Provider for MockProvider {
        fn name(&self) -> &str {
            "mock"
        }

        fn context_window(&self) -> usize {
            1_000
        }

        async fn stream(
            &self,
            _request: ProviderRequest,
            tx: mpsc::Sender<anyhow::Result<StreamEvent>>,
            cancel: CancellationToken,
        ) -> anyhow::Result<()> {
            let script = self
                .script
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
                .expect("script runs once");
            match script {
                Script::Events(events) => {
                    for event in events {
                        let _ = tx.send(Ok(event)).await;
                    }
                    Ok(())
                }
                Script::StreamError(message) => {
                    let _ = tx.send(Err(anyhow!("{message}"))).await;
                    Ok(())
                }
                Script::StreamErrorThenHang(message) => {
                    let _ = tx.send(Err(anyhow!("{message}"))).await;
                    std::future::pending::<()>().await;
                    Ok(())
                }
                Script::ReturnError(message) => Err(anyhow!("{message}")),
                Script::HangPastCancel(events) => {
                    for event in events {
                        let _ = tx.send(Ok(event)).await;
                    }
                    std::future::pending::<()>().await;
                    Ok(())
                }
                Script::WaitForCancel => {
                    cancel.cancelled().await;
                    Ok(())
                }
                Script::Panic => panic!("provider task panicked"),
            }
        }
    }

    fn mock(script: Script) -> Arc<dyn Provider> {
        Arc::new(MockProvider {
            script: std::sync::Mutex::new(Some(script)),
        })
    }

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "test-model".to_string(),
            system: "test-system".to_string(),
            messages: vec![ChatMessage::text(Role::User, "hello")],
            tools: Vec::new(),
            reasoning_effort: crate::config::ReasoningEffort::Auto,
        }
    }

    #[derive(Default)]
    struct RecordingSink {
        text_deltas: Vec<String>,
        usages: Vec<Usage>,
    }

    impl StreamSink for RecordingSink {
        fn text_delta(&mut self, delta: String) {
            self.text_deltas.push(delta);
        }

        fn usage(&mut self, usage: Usage) {
            self.usages.push(usage);
        }
    }

    fn recorded_usage() -> Usage {
        Usage {
            input_tokens: 10,
            output_tokens: 4,
            cached_tokens: Some(2),
        }
    }

    #[tokio::test]
    async fn turn_mode_forwards_text_and_usage_without_surfacing_refusal() {
        let cancel = CancellationToken::new();
        let mut sink = RecordingSink::default();
        let collected = collect_stream(
            &mock(Script::Events(vec![
                StreamEvent::TextDelta("hel".to_string()),
                StreamEvent::TextDelta("lo".to_string()),
                StreamEvent::Refusal("cannot help".to_string()),
                StreamEvent::Usage(recorded_usage()),
                StreamEvent::Usage(Usage {
                    input_tokens: 20,
                    output_tokens: 9,
                    cached_tokens: Some(5),
                }),
                StreamEvent::ToolCall(ToolCall {
                    id: "call-1".to_string(),
                    name: "bash".to_string(),
                    arguments: "{\"command\":\"true\"}".to_string(),
                }),
                StreamEvent::Done,
            ])),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;

        assert_eq!(collected.text, "hello");
        assert_eq!(sink.text_deltas, vec!["hel", "lo"]);
        let latest_usage = Usage {
            input_tokens: 20,
            output_tokens: 9,
            cached_tokens: Some(5),
        };
        assert_eq!(sink.usages, vec![latest_usage]);
        assert_eq!(collected.usage, Some(latest_usage));
        assert_eq!(collected.calls.len(), 1);
        assert!(collected.refused);
        assert!(collected.completed);
        assert_eq!(collected.end, RoundEnd::Completed);
    }

    #[tokio::test]
    async fn turn_cancellation_takes_precedence_over_stream_error() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut sink = RecordingSink::default();
        let collected = collect_stream(
            &mock(Script::StreamError("wire broke")),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;

        assert_eq!(collected.end, RoundEnd::Interrupted);
    }

    #[tokio::test]
    async fn summary_cancellation_marks_round_interrupted() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let collected = collect_stream(
            &mock(Script::WaitForCancel),
            request(),
            &cancel,
            CollectorMode::Summary,
        )
        .await;

        assert_eq!(collected.end, RoundEnd::Interrupted);
    }

    #[tokio::test]
    async fn turn_timeout_after_cancellation_reports_interrupted_timeout_failure() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut sink = RecordingSink::default();
        let collected = collect_stream_with_timeout(
            &mock(Script::HangPastCancel(Vec::new())),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
            Duration::from_millis(20),
        )
        .await;

        assert_eq!(
            collected.end,
            RoundEnd::Failed {
                interrupted: true,
                message: "provider stream did not stop after cancellation".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn turn_timeout_without_cancellation_reports_timeout_failure() {
        let cancel = CancellationToken::new();
        let mut sink = RecordingSink::default();
        let collected = collect_stream_with_timeout(
            &mock(Script::StreamErrorThenHang("wire broke")),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
            Duration::from_millis(20),
        )
        .await;

        assert_eq!(
            collected.end,
            RoundEnd::Failed {
                interrupted: false,
                message: "provider stream did not stop after cancellation".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn summary_timeout_after_cancellation_stays_interrupted() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let collected = collect_stream_with_timeout(
            &mock(Script::HangPastCancel(Vec::new())),
            request(),
            &cancel,
            CollectorMode::Summary,
            Duration::from_millis(20),
        )
        .await;

        assert_eq!(collected.end, RoundEnd::Interrupted);
    }

    #[tokio::test]
    async fn summary_timeout_preserves_prior_stream_error() {
        let cancel = CancellationToken::new();
        let collected = collect_stream_with_timeout(
            &mock(Script::StreamErrorThenHang("wire broke")),
            request(),
            &cancel,
            CollectorMode::Summary,
            Duration::from_millis(20),
        )
        .await;

        assert_eq!(
            collected.end,
            RoundEnd::Failed {
                interrupted: false,
                message: "summary provider stream error: wire broke".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn stream_and_provider_errors_are_classified_per_mode() {
        let cancel = CancellationToken::new();
        let mut sink = RecordingSink::default();

        let turn_stream = collect_stream(
            &mock(Script::StreamError("wire broke")),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;
        assert_eq!(
            turn_stream.end,
            RoundEnd::Failed {
                interrupted: false,
                message: "provider stream error: wire broke".to_string(),
            }
        );

        let summary_stream = collect_stream(
            &mock(Script::StreamError("wire broke")),
            request(),
            &cancel,
            CollectorMode::Summary,
        )
        .await;
        assert_eq!(
            summary_stream.end,
            RoundEnd::Failed {
                interrupted: false,
                message: "summary provider stream error: wire broke".to_string(),
            }
        );

        let turn_provider = collect_stream(
            &mock(Script::ReturnError("backend down")),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;
        assert_eq!(
            turn_provider.end,
            RoundEnd::Failed {
                interrupted: false,
                message: "provider error: backend down".to_string(),
            }
        );

        let summary_provider = collect_stream(
            &mock(Script::ReturnError("backend down")),
            request(),
            &cancel,
            CollectorMode::Summary,
        )
        .await;
        assert_eq!(
            summary_provider.end,
            RoundEnd::Failed {
                interrupted: false,
                message: "summary provider error: backend down".to_string(),
            }
        );
    }

    #[tokio::test]
    async fn provider_errors_redact_credentials_across_turn_and_summary_modes() {
        let cancel = CancellationToken::new();
        let mut sink = RecordingSink::default();

        let stream_error =
            "HTTP 429 rate limit exceeded; Authorization: Bearer sk-live-SECRET123456";
        let turn_stream = collect_stream(
            &mock(Script::StreamError(stream_error)),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;
        let RoundEnd::Failed { message, .. } = turn_stream.end else {
            panic!("expected failed turn stream");
        };
        assert!(message.contains("HTTP 429"), "{message}");
        assert!(message.contains("rate limit"), "{message}");
        assert!(!message.contains("SECRET123456"), "{message}");
        assert!(
            crate::provider::retry::is_retryable_provider_error(&message),
            "{message}"
        );

        let summary_stream = collect_stream(
            &mock(Script::StreamError(stream_error)),
            request(),
            &cancel,
            CollectorMode::Summary,
        )
        .await;
        let RoundEnd::Failed { message, .. } = summary_stream.end else {
            panic!("expected failed summary stream");
        };
        assert!(!message.contains("SECRET123456"), "{message}");

        let provider_error = "upstream failed for https://user:pass@example.com/?api_key=topsecret";
        let turn_provider = collect_stream(
            &mock(Script::ReturnError(provider_error)),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;
        let RoundEnd::Failed { message, .. } = turn_provider.end else {
            panic!("expected failed provider turn");
        };
        assert!(message.starts_with("provider error:"), "{message}");
        assert!(!message.contains("pass@"), "{message}");
        assert!(!message.contains("topsecret"), "{message}");

        let summary_provider = collect_stream(
            &mock(Script::ReturnError(provider_error)),
            request(),
            &cancel,
            CollectorMode::Summary,
        )
        .await;
        let RoundEnd::Failed { message, .. } = summary_provider.end else {
            panic!("expected failed provider summary");
        };
        assert!(message.starts_with("summary provider error:"), "{message}");
        assert!(!message.contains("pass@"), "{message}");
        assert!(!message.contains("topsecret"), "{message}");
    }

    #[tokio::test]
    async fn provider_task_panic_is_classified_per_mode() {
        let cancel = CancellationToken::new();
        let mut sink = RecordingSink::default();

        let turn = collect_stream(
            &mock(Script::Panic),
            request(),
            &cancel,
            CollectorMode::Turn { sink: &mut sink },
        )
        .await;
        match turn.end {
            RoundEnd::Failed {
                interrupted,
                message,
            } => {
                assert!(!interrupted);
                assert!(message.starts_with("provider task failed: "), "{message}");
            }
            other => panic!("expected provider task failure, got {other:?}"),
        }

        let summary = collect_stream(
            &mock(Script::Panic),
            request(),
            &cancel,
            CollectorMode::Summary,
        )
        .await;
        match summary.end {
            RoundEnd::Failed {
                interrupted,
                message,
            } => {
                assert!(!interrupted);
                assert!(
                    message.starts_with("summary provider task failed: "),
                    "{message}"
                );
            }
            other => panic!("expected summary provider task failure, got {other:?}"),
        }
    }
}
