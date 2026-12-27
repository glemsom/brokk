//! `brokk ctl skill` handler.
//!
//! [`SkillCtl`] wraps another [`CtlHandler`] (normally [`HostCtl`]) and
//! overrides only `skill`. Every other method delegates unchanged, so the
//! `open_in_browser`/`notify` pair keeps working under subagent wrappers too.
//!
//! `skill` resolves the loader's catalog and returns the canonical activation
//! payload (see [`crate::skills::Skill::activation_payload`]) on first use.
//! The body is capped at [`MAX_BODY_BYTES`] with one explicit truncation line.
//! A repeat activation of the same identity returns the short already-active
//! note instead, unless `force` is set; `force` re-renders the full payload.
//! Every activation, including a deduplicated one, records a `skill_invoked`
//! transcript event before the activation is committed. An unknown name is a
//! method error (CLI exit 1) with no payload.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::ctl::methods::{delegate_ctl, CtlError, CtlHandler, CtlResult};
use crate::session::Session;
use crate::skills::SkillLoader;

/// Notified after a model-initiated `skill` call resolves successfully.
///
/// The arguments are the skill name and its source (`user`/`workspace`). The
/// TUI tags each handler's notifier with its session id so main and subagent
/// invocations update the owning agent tab's trust rail.
pub type SkillNotifier = Arc<dyn Fn(&str, &str) + Send + Sync>;

/// A [`CtlHandler`] that adds skill resolution around an inner handler.
pub struct SkillCtl<H: CtlHandler> {
    inner: H,
    loader: Arc<RwLock<SkillLoader>>,
    session: Session,
    notifier: Option<SkillNotifier>,
}

impl<H: CtlHandler> SkillCtl<H> {
    pub fn new(inner: H, loader: Arc<RwLock<SkillLoader>>, session: Session) -> Self {
        Self {
            inner,
            loader,
            session,
            notifier: None,
        }
    }

    /// Installs a callback for successful model-initiated skill use.
    pub fn with_notifier(mut self, notifier: SkillNotifier) -> Self {
        self.notifier = Some(notifier);
        self
    }

    pub fn inner(&self) -> &H {
        &self.inner
    }
}

#[async_trait]
impl<H: CtlHandler> CtlHandler for SkillCtl<H> {
    delegate_ctl!(inner;
        open_in_browser(target: String),
        notify(title: String, body: String),
        subagent_spawn(prompt: String, name: Option<String>),
        subagent_wait(id: String),
        subagent_status(id: String),
        compact(),
        mcp_call(server: String, tool: String, arguments: Value),
        mcp_list(server: Option<String>),
        mcp_describe(server: String, tool: Option<String>),
    );

    async fn skill(&self, name: String, force: bool) -> CtlResult<Value> {
        let skill = {
            let loader = self
                .loader
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            loader.get(&name).cloned()
        }
        .ok_or_else(|| CtlError::method(format!("unknown skill: {name}")))?;

        let text = skill.deliver_activation(self.session.skill_activations(), force, |text| {
            crate::skills::record_activation(&self.session, &skill, text).map_err(|error| {
                CtlError::method(format!(
                    "failed to record skill invocation in the transcript: {error}"
                ))
            })
        })?;

        if let Some(notifier) = &self.notifier {
            notifier(&skill.name, skill.source.as_str());
        }

        Ok(json!(text))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Session;
    use crate::skills::SKILL_FILE;

    struct Inner;

    #[async_trait]
    impl CtlHandler for Inner {
        async fn open_in_browser(&self, target: String) -> CtlResult<Value> {
            Ok(json!({ "opened": target }))
        }

        async fn notify(&self, _title: String, _body: String) -> CtlResult<Value> {
            Ok(json!({ "notified": true }))
        }
    }

    struct Fixture {
        _tmp: tempfile::TempDir,
        loader: Arc<RwLock<SkillLoader>>,
        session: Session,
        dir: std::path::PathBuf,
    }

    fn fixture(body: &str) -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let user = tmp.path().join("user");
        let workspace = tmp.path().join("workspace");
        let deploy = user.join("deploy");
        std::fs::create_dir_all(&deploy).unwrap();
        std::fs::write(
            deploy.join(SKILL_FILE),
            format!("---\nname: deploy\ndescription: Deploy the app to staging\n---\n{body}"),
        )
        .unwrap();
        let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
        let loader = SkillLoader::with_roots(&user, &workspace);
        Fixture {
            _tmp: tmp,
            loader: Arc::new(RwLock::new(loader)),
            session,
            dir: std::fs::canonicalize(deploy).unwrap(),
        }
    }

    fn ctl(fixture: &Fixture) -> SkillCtl<Inner> {
        SkillCtl::new(Inner, fixture.loader.clone(), fixture.session.clone())
    }

    fn transcript(fixture: &Fixture) -> Vec<Value> {
        std::fs::read_to_string(fixture.session.transcript_path())
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn skill_returns_the_canonical_activation_payload_and_records_the_event() {
        let fixture = fixture("Deploy it.\n");
        let expected = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .activation_payload();
        let result = ctl(&fixture)
            .skill("deploy".to_string(), false)
            .await
            .unwrap();
        let text = result.as_str().unwrap();

        assert_eq!(text, expected);
        assert!(text.starts_with("<brokk-skill>\nname: deploy\nsource: user\n"));
        assert!(text.contains(&format!("directory: {}\n", fixture.dir.display())));
        assert!(text.contains("description: Deploy the app to staging\n"));
        assert!(text.contains("\n\nDeploy it.\n</brokk-skill>\n"));

        let events = transcript(&fixture);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["type"], "skill_invoked");
        assert_eq!(events[0]["name"], "deploy");
        assert_eq!(events[0]["source"], "user");
        assert_eq!(events[0]["path"], fixture.dir.display().to_string());
        assert_eq!(events[0]["bytes"], text.len() as u64);
    }

    #[tokio::test]
    async fn repeat_activation_returns_the_short_note_and_still_records_the_event() {
        let fixture = fixture("Deploy it.\n");
        let expected = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .activation_payload();
        let note = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .already_active_note();
        let ctl = ctl(&fixture);

        let first = ctl.skill("deploy".to_string(), false).await.unwrap();
        assert_eq!(first.as_str().unwrap(), expected);
        let second = ctl.skill("deploy".to_string(), false).await.unwrap();
        assert_eq!(second.as_str().unwrap(), note);
        assert!(!second.as_str().unwrap().contains("Deploy it."));

        let events = transcript(&fixture);
        assert_eq!(events.len(), 2, "deduplicated activations are audited too");
        assert_eq!(events[0]["type"], "skill_invoked");
        assert_eq!(events[0]["bytes"], expected.len() as u64);
        assert_eq!(events[1]["type"], "skill_invoked");
        assert_eq!(events[1]["name"], "deploy");
        assert_eq!(events[1]["source"], "user");
        assert_eq!(events[1]["path"], fixture.dir.display().to_string());
        assert_eq!(events[1]["bytes"], note.len() as u64);
    }

    #[tokio::test]
    async fn force_rerenders_the_full_payload_after_a_deduplicated_activation() {
        let fixture = fixture("Deploy it.\n");
        let expected = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .activation_payload();
        let ctl = ctl(&fixture);

        ctl.skill("deploy".to_string(), false).await.unwrap();
        ctl.skill("deploy".to_string(), false).await.unwrap();
        let forced = ctl.skill("deploy".to_string(), true).await.unwrap();

        assert_eq!(forced.as_str().unwrap(), expected);
        let events = transcript(&fixture);
        assert_eq!(events.len(), 3);
        assert_eq!(events[2]["bytes"], expected.len() as u64);
    }

    #[tokio::test]
    async fn a_failed_audit_does_not_mark_the_skill_active_and_retry_delivers_the_payload() {
        let fixture = fixture("Deploy it.\n");
        let expected = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .activation_payload();
        let dir = fixture.session.dir().to_path_buf();
        std::fs::remove_dir_all(&dir).unwrap();
        let ctl = ctl(&fixture);

        let error = ctl.skill("deploy".to_string(), false).await.unwrap_err();
        assert!(error.to_string().contains("failed to record"), "{error}");

        std::fs::create_dir_all(&dir).unwrap();
        let retry = ctl.skill("deploy".to_string(), false).await.unwrap();
        assert_eq!(
            retry.as_str().unwrap(),
            expected,
            "a failed audit must not suppress the retry's full payload"
        );
    }

    #[tokio::test]
    async fn main_and_subagent_activation_sets_are_isolated_and_a_new_session_starts_empty() {
        let fixture = fixture("Deploy it.\n");
        let expected = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .activation_payload();
        let note = fixture
            .loader
            .read()
            .unwrap()
            .get("deploy")
            .unwrap()
            .already_active_note();
        let root = fixture.session.dir().parent().unwrap();
        let subagent_session = Session::create_in(root).unwrap();
        let main = ctl(&fixture);
        let subagent = SkillCtl::new(Inner, fixture.loader.clone(), subagent_session);

        assert_eq!(
            main.skill("deploy".to_string(), false)
                .await
                .unwrap()
                .as_str()
                .unwrap(),
            expected
        );
        assert_eq!(
            subagent
                .skill("deploy".to_string(), false)
                .await
                .unwrap()
                .as_str()
                .unwrap(),
            expected,
            "a subagent starts with its own empty activation set"
        );
        assert_eq!(
            main.skill("deploy".to_string(), false)
                .await
                .unwrap()
                .as_str()
                .unwrap(),
            note,
            "the subagent activation did not mark the skill active in main"
        );
        assert_eq!(
            subagent
                .skill("deploy".to_string(), false)
                .await
                .unwrap()
                .as_str()
                .unwrap(),
            note,
            "the main activation did not mark the skill active in the subagent"
        );

        let fresh_session = Session::create_in(root).unwrap();
        let fresh = SkillCtl::new(Inner, fixture.loader.clone(), fresh_session);
        assert_eq!(
            fresh
                .skill("deploy".to_string(), false)
                .await
                .unwrap()
                .as_str()
                .unwrap(),
            expected,
            "a new session starts empty"
        );
    }

    #[tokio::test]
    async fn a_notifier_observes_model_initiated_skill_use() {
        let fixture = fixture("body\n");
        let seen: Arc<std::sync::Mutex<Vec<(String, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let ctl = ctl(&fixture).with_notifier(Arc::new(move |name, source| {
            recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((name.to_string(), source.to_string()));
        }));

        ctl.skill("deploy".to_string(), false).await.unwrap();

        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![("deploy".to_string(), "user".to_string())]
        );
    }

    #[tokio::test]
    async fn unknown_skill_is_a_method_error_without_a_transcript_event() {
        let fixture = fixture("body\n");
        let error = ctl(&fixture)
            .skill("nope".to_string(), false)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("unknown skill: nope"));
        assert!(transcript(&fixture).is_empty());
    }

    #[tokio::test]
    async fn host_methods_delegate_to_the_inner_handler() {
        let fixture = fixture("body\n");
        let ctl = ctl(&fixture);

        assert_eq!(
            ctl.open_in_browser("https://example.com".to_string())
                .await
                .unwrap(),
            json!({ "opened": "https://example.com" })
        );
        assert_eq!(
            ctl.notify("t".to_string(), "b".to_string()).await.unwrap(),
            json!({ "notified": true })
        );
    }

    #[tokio::test]
    async fn body_over_the_cap_gets_one_truncation_line() {
        let body = "x".repeat(crate::skills::MAX_BODY_BYTES + 5);
        let fixture = fixture(&body);
        let result = ctl(&fixture)
            .skill("deploy".to_string(), false)
            .await
            .unwrap();
        let text = result.as_str().unwrap();

        assert!(text.starts_with("<brokk-skill>\n"));
        let (body, warning) = text
            .split_once("\n\n")
            .and_then(|(_, rest)| rest.split_once("\n\ntruncated — full file at "))
            .expect("header, body, and truncation line");
        assert_eq!(body.len(), crate::skills::MAX_BODY_BYTES);
        assert!(body.chars().all(|ch| ch == 'x'));
        assert!(warning.contains("deploy/SKILL.md"));
        assert_eq!(text.matches("truncated — full file at").count(), 1);
    }
}
