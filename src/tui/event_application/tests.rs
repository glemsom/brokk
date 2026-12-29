use super::super::tab_session::QueuedMessage;
use super::super::AgentTab;
use super::*;
use crate::agent::{AgentParams, AgentRuntime, ProviderFactory};
use crate::config::Config;
use crate::sandbox::{Posture, Sandbox};
use crate::session::Session;
use crate::subagent::SubagentTabInfo;
use crate::tui::tabs::CloseRequest;
use std::sync::{Arc, RwLock};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

fn view() -> ViewFacts {
    ViewFacts { follow_tail: true }
}

fn sub(name: &str) -> AgentTab {
    AgentTab::new(name, "subagent")
}

fn running_sub(name: &str) -> AgentTab {
    let mut tab = sub(name);
    tab.session_mut()
        .admit_turn(CancellationToken::new(), Instant::now());
    tab
}

/// A runtime-backed subagent info, mirroring the spawn constructor's inputs
/// so job routing and the terminal latch behave as in production.
fn job_info(name: &str) -> SubagentTabInfo {
    let root = tempfile::tempdir().unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let session = Session::create_in(&root.path().join("session")).unwrap();
    let config = Config::default();
    let sandbox = Arc::new(
        Sandbox::with_brokk_exe(
            &config,
            &workspace,
            session.dir(),
            &session.tmp_dir(),
            Posture::Unsafe,
            &std::env::current_exe().unwrap(),
        )
        .unwrap(),
    );
    let provider_factory: ProviderFactory =
        Arc::new(|_, _| Err(anyhow::anyhow!("no provider in event-application tests")));
    let runtime = AgentRuntime::new(
        AgentParams {
            provider_factory,
            sandbox,
            session: session.clone(),
            config: Arc::new(RwLock::new(config)),
            initial_context: String::new(),
            skills_catalog: String::new(),
            mcp_catalog: String::new(),
        },
        "You are Brokk.",
    );
    SubagentTabInfo {
        id: "job-1".to_string(),
        name: name.to_string(),
        role: "subagent".to_string(),
        prompt: "do the work".to_string(),
        runtime,
        cancel: CancellationToken::new(),
        session_id: session.id().to_string(),
        session_dir: session.dir().to_path_buf(),
        model: "worker-model".to_string(),
        context_window: 64_000,
        turn_cap: 12,
    }
}

#[test]
fn late_events_for_removed_tabs_are_ignored() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let ghost = AgentTab::new("ghost", "subagent").id;
    assert!(apply_event(ghost, AgentEvent::Done, &mut tabs, view(), Instant::now()).is_none());
    assert!(apply_job_state("no-job", JobState::Done, &mut tabs).is_none());
}

#[test]
fn compaction_reply_settles_on_done_with_the_notice() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let id = tabs.push(sub("worker"));
    let (reply_tx, mut reply_rx) = oneshot::channel();
    tabs.register_compact_reply(id, reply_tx);
    tabs.tab_mut(id)
        .unwrap()
        .session_mut()
        .admit_compaction(CancellationToken::new());

    apply_event(
        id,
        AgentEvent::CompactionNotice("context compacted".to_string()),
        &mut tabs,
        view(),
        Instant::now(),
    );
    assert!(
        !reply_rx.try_recv().is_ok(),
        "the notice alone must not settle the reply"
    );
    apply_event(id, AgentEvent::Done, &mut tabs, view(), Instant::now());

    let result = reply_rx.try_recv().expect("Done settles the reply");
    assert_eq!(result.unwrap(), "context compacted");
}

#[test]
fn compaction_error_fails_the_reply_on_done() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let id = tabs.push(sub("worker"));
    let (reply_tx, mut reply_rx) = oneshot::channel();
    tabs.register_compact_reply(id, reply_tx);
    tabs.tab_mut(id)
        .unwrap()
        .session_mut()
        .admit_compaction(CancellationToken::new());

    apply_event(
        id,
        AgentEvent::Error("compaction failed: boom".to_string()),
        &mut tabs,
        view(),
        Instant::now(),
    );
    apply_event(id, AgentEvent::Done, &mut tabs, view(), Instant::now());

    let result = reply_rx.try_recv().expect("Done settles the reply");
    assert_eq!(result.unwrap_err(), "compaction failed: boom");
}

#[test]
fn closing_tab_removal_suppresses_queued_dispatch() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let id = tabs.push(running_sub("worker"));
    tabs.tab_mut(id)
        .unwrap()
        .session_mut()
        .queue_message(QueuedMessage::text("never dispatched"));
    assert!(matches!(
        tabs.request_close(id),
        CloseRequest::Cancelled { .. }
    ));

    let effects = apply_event(id, AgentEvent::Done, &mut tabs, view(), Instant::now())
        .expect("the settling event still produces effects");

    assert!(tabs.tab(id).is_none(), "the closing tab is removed");
    assert!(
        tabs.pending_dispatches().is_empty(),
        "removal skips the completion path: no queued follow-up dispatches"
    );
    assert_eq!(effects.close_policy, ClosePolicy::None);
    assert!(effects.removed.is_some());
    assert!(effects.finished.is_none());
}

#[test]
fn auto_close_effect_requires_a_finished_job() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let plain = tabs.push(running_sub("plain"));
    let (job, _job_id) = tabs.push_subagent(job_info("worker"));

    // A finished job's own Done settles the auto-close evaluation.
    tabs.tab_mut(job)
        .unwrap()
        .session_mut()
        .note_job_state(JobState::Done);
    let effects = apply_event(job, AgentEvent::Done, &mut tabs, view(), Instant::now())
        .expect("job tab exists");
    assert_eq!(effects.close_policy, ClosePolicy::AutoClose);
    assert!(effects.finished.is_none());

    // A follow-up Done on a job whose manager never reported termination does
    // not consult the policy.
    let effects = apply_event(plain, AgentEvent::Done, &mut tabs, view(), Instant::now())
        .expect("plain tab exists");
    assert_eq!(effects.close_policy, ClosePolicy::None);
}

#[test]
fn queued_follow_up_dispatches_on_an_open_tab() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let id = tabs.push(running_sub("worker"));
    tabs.tab_mut(id)
        .unwrap()
        .session_mut()
        .queue_message(QueuedMessage::text("follow-up"));

    apply_event(id, AgentEvent::Done, &mut tabs, view(), Instant::now()).unwrap();

    assert_eq!(tabs.pending_dispatches().len(), 1);
    assert_eq!(tabs.pending_dispatches()[0].1.text, "follow-up");
    assert!(tabs
        .tab(id)
        .unwrap()
        .transcript_snapshot()
        .has_pending_dispatch());
}

#[test]
fn active_tabs_get_footer_status_and_tail_scroll() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let id = tabs.push(sub("worker"));
    tabs.activate_id(id).unwrap();

    let effects = apply_event(
        id,
        AgentEvent::TextDelta("streaming".to_string()),
        &mut tabs,
        view(),
        Instant::now(),
    )
    .unwrap();
    assert!(effects.status.is_none(), "deltas carry no footer status");
    assert!(effects.scroll, "an active, tail-following view scrolls");

    let effects = apply_event(
        id,
        AgentEvent::Error("boom\nsecond line".to_string()),
        &mut tabs,
        view(),
        Instant::now(),
    )
    .unwrap();
    assert_eq!(
        effects.status,
        Some(("error: boom".to_string(), Duration::from_secs(5)))
    );
}

#[test]
fn interrupt_notice_raises_the_chrome_flag() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let id = tabs.push(running_sub("worker"));
    tabs.activate_id(id).unwrap();

    let effects = apply_event(
        id,
        AgentEvent::Notice(crate::agent::INTERRUPTED_NOTICE.to_string()),
        &mut tabs,
        view(),
        Instant::now(),
    )
    .unwrap();

    assert!(effects.interrupted);
    assert_eq!(
        effects.status,
        Some((
            crate::agent::INTERRUPTED_NOTICE.to_string(),
            Duration::from_secs(4)
        ))
    );
}

#[test]
fn job_state_latches_terminal_and_asks_for_auto_close() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let (id, _job) = tabs.push_subagent(job_info("worker"));

    let effects = apply_job_state("job-1", JobState::Done, &mut tabs).unwrap();
    assert_eq!(
        effects.finished,
        Some(FinishedJob {
            name: "worker".to_string(),
            failed: false
        })
    );
    assert_eq!(effects.close_policy, ClosePolicy::AutoClose);
    assert!(
        tabs.tab(id).unwrap().transcript_snapshot().job_finished(),
        "the terminal latch survives"
    );
}

#[test]
fn closing_tab_job_state_removal_preempts_the_finish_effects() {
    let mut tabs = TabRegistry::new(AgentTab::main(std::path::Path::new("."), "unsafe"));
    let (id, _job) = tabs.push_subagent(job_info("worker"));
    assert!(matches!(
        tabs.request_close(id),
        CloseRequest::Cancelled { .. }
    ));

    let effects = apply_job_state("job-1", JobState::Done, &mut tabs).unwrap();

    assert!(tabs.tab(id).is_none());
    assert!(
        effects.removed.is_some_and(|removed| removed.keep_toasts),
        "the completion toast outlives the tab"
    );
    assert!(
        effects.finished.is_none(),
        "a preempted finish produces no marker or toast"
    );
    assert_eq!(effects.close_policy, ClosePolicy::None);
}
