//! `bash` tool schema, execution, and output capture.
//!
//! Contract: `docs/architecture.md` — bash.rs section (capture, inline cap,
//! pointer format, exit codes).
//!
//! Every call runs through [`Sandbox::command`], so cwd and the environment
//! are always the sandbox's.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use crate::git_hooks::{self, GitHookWarning};
use crate::provider::ToolDefinition;
use crate::sandbox::{Sandbox, DEFAULT_TIMEOUT_SECS, MAX_TIMEOUT_SECS};
use crate::session::{Session, TranscriptEvent};

/// Output below this many bytes is returned inline to the model.
pub const INLINE_CAP_BYTES: usize = 32 * 1024;

/// Hard cap on captured output; beyond this the capture file stops growing.
pub const CAPTURE_CAP_BYTES: u64 = 64 * 1024 * 1024;

/// Exit code reported when Brokk kills a call on timeout or interruption.
pub const TIMEOUT_EXIT_CODE: i32 = 124;

/// Size of the pipe read buffer. Small enough that truncation is prompt.
const READ_CHUNK: usize = 64 * 1024;

/// The `bash` tool definition registered with the LLM provider.
///
/// Exactly one function named `bash`, with required `command` and
/// `description` strings and an optional per-call `timeout` in seconds. The
/// description is the model's only documentation of cwd, capture, timeouts,
/// exit codes, and how to write the human-readable call description.
pub fn tool_definition() -> serde_json::Value {
    static VIEW: OnceLock<serde_json::Value> = OnceLock::new();
    VIEW.get_or_init(|| {
        let tool = tool();
        serde_json::json!({
            "type": "function",
            "function": {
                "name": tool.name.as_str(),
                "description": tool.description.as_str(),
                "parameters": tool.parameters.clone(),
            }
        })
    })
    .clone()
}

fn build_tool() -> ToolDefinition {
    let max_timeout = format_number_with_commas(MAX_TIMEOUT_SECS);
    let description = format!(
        "Run a bash command in the workspace. stdout and stderr are captured together; \
    output under 32 KiB is returned inline, larger output is saved to a file with its \
    path and metadata. Capture is hard-capped at 64 MiB. The default timeout is \
    {DEFAULT_TIMEOUT_SECS} seconds and the maximum is {max_timeout} seconds; a timeout \
    kills the process group and reports exit code 124. A process killed by a signal is \
    reported as 'killed by signal <n>'. Every call must include `description`: one short \
    plain-language sentence, in the user's language and active voice, ~5-10 words, saying \
    what the command does for a person who cannot see it. Never echo flags, paths, or \
    command text — describe the intent and effect. Examples: `git status` -> \"Show \
    working tree status\"; `git reset --hard origin/main` -> \"Discard local changes and \
    match remote main\"."
    );
    let timeout_description = format!(
        "Per-call timeout in seconds, from 1 to {max_timeout} seconds. \
    Defaults to {DEFAULT_TIMEOUT_SECS} seconds."
    );
    let description_description =
        "Short plain-language sentence describing what the command does; see the tool \
    description for the writing guidance.";
    ToolDefinition {
        name: "bash".to_string(),
        description,
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Bash command to execute."
                },
                "description": {
                    "type": "string",
                    "description": description_description
                },
                "timeout": {
                    "type": "integer",
                    "description": timeout_description,
                    "minimum": 1,
                    "maximum": MAX_TIMEOUT_SECS
                }
            },
            "required": ["command", "description"],
            "additionalProperties": false
        }),
    }
}

/// The `bash` provider tool definition, built once for every runtime request.
pub fn tool() -> &'static ToolDefinition {
    static TOOL: OnceLock<ToolDefinition> = OnceLock::new();
    TOOL.get_or_init(build_tool)
}

fn format_number_with_commas(value: u64) -> String {
    let digits = value.to_string();
    let mut formatted = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            formatted.push(',');
        }
        formatted.push(digit);
    }
    formatted
}

/// One model-issued `bash` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashCall {
    pub command: String,
    pub description: String,
    pub timeout: Option<u64>,
}

impl BashCall {
    pub fn new(
        command: impl Into<String>,
        description: impl Into<String>,
        timeout: Option<u64>,
    ) -> Self {
        Self {
            command: command.into(),
            description: description.into(),
            timeout,
        }
    }

    /// The effective timeout after applying the default and the hard cap.
    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .clamp(1, MAX_TIMEOUT_SECS)
    }
}

/// The result of one `bash` call, including the exact text shown to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashOutcome {
    /// Exit code; `None` when the process died from a signal Brokk did not send.
    /// Timeouts and interruptions report `Some(124)`.
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// Inline text or pointer text, exactly as the model sees it.
    pub output: String,
    pub inline: bool,
    /// Capture file path (always present; it is written for every call).
    pub path: Option<PathBuf>,
    pub bytes: u64,
    /// Newline count in the capture file (a trailing partial line is not counted).
    pub lines: u64,
    /// Whether the 64 MiB capture cap was hit.
    pub truncated: bool,
    /// Whether the call was killed because it exceeded its timeout (exit 124).
    pub timed_out: bool,
    /// Whether the call was killed because the turn was cancelled (Esc).
    pub interrupted: bool,
    /// Wall-clock duration from spawn until the child status and output capture
    /// were collected.
    pub elapsed: Duration,
    /// Hook-machinery change detected during this call, if any.
    pub git_hook_warning: Option<GitHookWarning>,
}

impl BashOutcome {
    /// The transcript event that records exactly what the model saw.
    pub fn transcript_event(&self, call_id: impl Into<String>) -> TranscriptEvent {
        TranscriptEvent::tool_result(
            call_id,
            self.exit_code,
            self.output.clone(),
            self.inline,
            self.path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            self.bytes,
            self.lines,
            self.truncated,
            self.elapsed.as_secs_f64(),
        )
    }
}

struct Capture {
    bytes: u64,
    lines: u64,
    truncated: bool,
}

/// Runs one `bash` call and captures its output.
///
/// `seq` names the capture file (`<session.output_dir()>/<seq>.log`). The cancel
/// token is cooperative: when it fires, the child's whole process group is
/// killed with `SIGKILL`, partial output is kept, and the outcome is marked
/// `interrupted`.
pub async fn execute(
    sandbox: &Sandbox,
    session: &Session,
    call: &BashCall,
    seq: usize,
    cancel: CancellationToken,
) -> Result<BashOutcome> {
    let timeout_secs = call.effective_timeout_secs();
    let output_dir = session.output_dir();
    crate::state_file::ensure_private_dir(&output_dir).with_context(|| {
        format!(
            "failed to prepare session output directory {}",
            output_dir.display()
        )
    })?;
    let path = output_dir.join(format!("{seq}.log"));
    let capture_file = crate::state_file::create_new_owner_only(&path)
        .with_context(|| format!("failed to create capture file {}", path.display()))?;

    let (read_end, stdout_end, stderr_end) = output_pipe()?;
    let hooks_before = git_hooks::snapshot(&sandbox.writable().workspace);

    let mut command = sandbox.command(&call.command);
    command.stdin(Stdio::null());
    command.stdout(Stdio::from(stdout_end));
    command.stderr(Stdio::from(stderr_end));
    command.kill_on_drop(true);
    // Both postures run the same child hardening. The bubblewrap posture gets it
    // as defence in depth against a setuid/setgid binary inside the sandbox; the
    // unsafe posture runs bash as the user, and NNP only refuses privilege
    // *elevation*, which the user already holds, so it costs nothing there.
    //
    // NNP survives every later execve and cannot be unset, so one call here
    // covers the whole process tree this call spawns.
    //
    // SAFETY: runs in the forked child between fork and exec, so it touches only
    // this process: `PR_SET_NO_NEW_PRIVS` takes no arguments to dereference and
    // the flags after the option are zero. Failing to set it degrades the
    // posture, so the error is returned and the spawn fails instead of
    // continuing unhardened.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let started = tokio::time::Instant::now();
    let mut child = command
        .spawn()
        .with_context(|| format!("failed to spawn bash command: {}", call.command))?;
    // Dropping the Command closes the parent's copies of the pipe write ends;
    // otherwise the read end would never see EOF.
    drop(command);
    let pid = child
        .id()
        .ok_or_else(|| anyhow::anyhow!("spawned child has no pid"))?;

    let reader_read = tokio::fs::File::from_std(read_end);
    let capture_out = tokio::fs::File::from_std(capture_file);
    let reader = tokio::spawn(async move { capture(reader_read, capture_out).await });

    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);
    let mut timed_out = false;
    let mut interrupted = false;

    let status = loop {
        tokio::select! {
            result = child.wait() => break result.context("failed to wait for bash command")?,
            _ = cancel.cancelled(), if !timed_out && !interrupted => {
                interrupted = true;
                kill_process_group(pid);
            }
            _ = tokio::time::sleep_until(deadline), if !timed_out && !interrupted => {
                timed_out = true;
                kill_process_group(pid);
            }
        }
    };

    let hooks_after = git_hooks::snapshot(&sandbox.writable().workspace);
    let git_hook_warning = git_hooks::diff(hooks_before, hooks_after);
    if let Some(warning) = &git_hook_warning {
        tracing::warn!(%warning, "git hook machinery changed during a sandboxed command");
        sandbox.record_git_hook_warning(warning.clone());
    }

    let capture = reader
        .await
        .context("output capture task panicked")?
        .context("failed to capture command output")?;
    let elapsed = started.elapsed();

    let signal = exit_status_signal(&status);
    let exit_code = if timed_out || interrupted {
        Some(TIMEOUT_EXIT_CODE)
    } else {
        exit_status_code(&status)
    };

    let inline = capture.bytes < INLINE_CAP_BYTES as u64;
    let status_line = status_line(
        exit_code,
        signal,
        timed_out,
        interrupted,
        timeout_secs,
        elapsed,
    );
    let output = if inline {
        let content = std::fs::read(&path)
            .with_context(|| format!("failed to read capture file {}", path.display()))?;
        let content = String::from_utf8_lossy(&content);
        format!("{status_line}\n\n{content}")
    } else {
        pointer_text(
            &status_line,
            &path,
            capture.bytes,
            capture.lines,
            capture.truncated,
        )
    };

    Ok(BashOutcome {
        exit_code,
        signal,
        output,
        inline,
        path: Some(path),
        bytes: capture.bytes,
        lines: capture.lines,
        truncated: capture.truncated,
        timed_out,
        interrupted,
        elapsed,
        git_hook_warning,
    })
}

/// Formats a wall-clock duration for model-facing tool results.
///
/// Always uses seconds with two decimal places so short and long commands are
/// easy to compare and multi-hour runs stay readable.
pub fn format_elapsed(elapsed: Duration) -> String {
    format!("{:.2}s", elapsed.as_secs_f64())
}

/// Reads the shared stdout/stderr pipe into the capture file until EOF.
///
/// Writing stops at [`CAPTURE_CAP_BYTES`], but the pipe is drained regardless so
/// the child never blocks. The directory preflight in [`execute`] uses tiny
/// synchronous `std::fs` calls; they are one-shot per bash call and measured in
/// microseconds, so an extra blocking-pool hop is not warranted here.
async fn capture(mut read: tokio::fs::File, mut out: tokio::fs::File) -> std::io::Result<Capture> {
    let mut buffer = vec![0u8; READ_CHUNK];
    let mut bytes: u64 = 0;
    let mut lines: u64 = 0;
    let mut truncated = false;

    loop {
        let read_len = read.read(&mut buffer).await?;
        if read_len == 0 {
            break;
        }
        if truncated {
            continue;
        }
        let remaining = CAPTURE_CAP_BYTES - bytes;
        let take = (read_len as u64).min(remaining) as usize;
        if take > 0 {
            out.write_all(&buffer[..take]).await?;
            bytes += take as u64;
            lines += buffer[..take].iter().filter(|byte| **byte == b'\n').count() as u64;
        }
        if take < read_len {
            truncated = true;
        }
    }

    out.flush().await?;
    Ok(Capture {
        bytes,
        lines,
        truncated,
    })
}

fn status_line(
    exit_code: Option<i32>,
    signal: Option<i32>,
    timed_out: bool,
    interrupted: bool,
    timeout_secs: u64,
    elapsed: Duration,
) -> String {
    let status = if interrupted {
        format!("exit code: {TIMEOUT_EXIT_CODE} (interrupted)")
    } else if timed_out {
        format!("exit code: {TIMEOUT_EXIT_CODE} (timed out after {timeout_secs}s)")
    } else if let Some(signal) = signal {
        format!("exit code: killed by signal {signal}")
    } else if let Some(code) = exit_code {
        format!("exit code: {code}")
    } else {
        "exit code: unknown".to_string()
    };
    format!("{status} · elapsed {}", format_elapsed(elapsed))
}

fn pointer_text(
    status_line: &str,
    path: &std::path::Path,
    bytes: u64,
    lines: u64,
    truncated: bool,
) -> String {
    let cap_warning = if truncated {
        "\nwarning: capture hit the 64 MiB limit; output beyond that point is lost."
    } else {
        ""
    };
    format!(
        "{status_line}\n\
         output: {}\n\
         bytes: {bytes}\n\
         lines: {lines}\n\
         hint: output is large; inspect it with head/grep/sed/wc — do not cat the whole file.\
         {cap_warning}",
        path.display()
    )
}

/// Creates a pipe whose write end can be passed to both stdout and stderr.
///
/// A single pipe (rather than two) keeps the child's write ordering.
fn output_pipe() -> Result<(std::fs::File, std::fs::File, std::fs::File)> {
    use std::os::unix::io::FromRawFd;

    let mut fds = [0i32; 2];
    let result = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("failed to create output pipe");
    }
    let read_end = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let write_end = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let write_clone = write_end
        .try_clone()
        .context("failed to duplicate output pipe write end")?;
    Ok((read_end, write_end, write_clone))
}

/// Kills the child's whole process group with `SIGKILL`, falling back to the
/// child pid if the group is somehow unavailable.
fn kill_process_group(pid: u32) {
    let pid = pid as libc::pid_t;
    unsafe {
        if libc::kill(-pid, libc::SIGKILL) != 0 {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn exit_status_code(status: &std::process::ExitStatus) -> Option<i32> {
    status.code()
}

fn exit_status_signal(status: &std::process::ExitStatus) -> Option<i32> {
    use std::os::unix::process::ExitStatusExt;
    status.signal()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::sandbox::Posture;
    use std::path::Path;
    use std::time::Instant;

    struct Fixture {
        _tmp: tempfile::TempDir,
        workspace: PathBuf,
        session: Session,
        sandbox: Sandbox,
    }

    impl Fixture {
        fn new(posture: Posture) -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let workspace = tmp.path().join("workspace");
            std::fs::create_dir_all(&workspace).unwrap();
            let sessions = tmp.path().join("sessions");
            let session = Session::create_in(&sessions).unwrap();
            let config = Config::default();
            let exe = std::env::current_exe().unwrap();
            let sandbox =
                Sandbox::with_brokk_exe(&config, &workspace, session.layout(), posture, &exe)
                    .unwrap();
            Self {
                _tmp: tmp,
                workspace,
                session,
                sandbox,
            }
        }

        async fn run(&self, command: &str, timeout: Option<u64>, seq: usize) -> BashOutcome {
            execute(
                &self.sandbox,
                &self.session,
                &BashCall::new(command, "", timeout),
                seq,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        }
    }

    #[test]
    fn bash_tool_definition_is_constructed_once() {
        let first = tool();
        let second = tool();
        assert!(std::ptr::eq(first, second));
        let definition = tool_definition();
        assert_eq!(first.name, "bash");
        assert_eq!(first.description, definition["function"]["description"]);
        assert_eq!(first.parameters, definition["function"]["parameters"]);
    }

    #[test]
    fn tool_definition_requires_description_with_writing_guidance() {
        let definition = tool_definition();
        let parameters = &definition["function"]["parameters"];

        assert_eq!(parameters["properties"]["description"]["type"], "string");
        assert_eq!(
            parameters["required"],
            serde_json::json!(["command", "description"])
        );

        let tool_description = definition["function"]["description"]
            .as_str()
            .expect("tool description string");
        for phrase in [
            "description",
            "active voice",
            "user's language",
            "5-10 words",
            "Never echo flags, paths, or command text",
            "Show working tree status",
            "Discard local changes and match remote main",
        ] {
            assert!(
                tool_description.contains(phrase),
                "missing {phrase:?}: {tool_description}"
            );
        }

        let parameter_description = parameters["properties"]["description"]["description"]
            .as_str()
            .expect("description parameter description");
        assert!(
            parameter_description.contains("tool description"),
            "parameter description should point to the tool description: {parameter_description}"
        );
    }

    #[test]
    fn tool_definition_has_one_bash_function_with_command_and_timeout() {
        let definition = tool_definition();

        assert_eq!(definition["type"], "function");
        assert_eq!(definition["function"]["name"], "bash");
        let parameters = &definition["function"]["parameters"];
        assert_eq!(parameters["type"], "object");
        assert_eq!(parameters["properties"]["command"]["type"], "string");
        assert_eq!(parameters["properties"]["timeout"]["type"], "integer");
        assert_eq!(
            parameters["required"],
            serde_json::json!(["command", "description"])
        );
        assert_eq!(parameters["additionalProperties"], false);

        assert_eq!(parameters["properties"]["timeout"]["minimum"], 1);
        assert_eq!(parameters["properties"]["timeout"]["maximum"], 86_400);
        assert_eq!(
            parameters["properties"]["timeout"]["maximum"],
            MAX_TIMEOUT_SECS
        );

        let description = definition["function"]["description"]
            .as_str()
            .expect("description string");
        assert!(description.contains("workspace"), "{description}");
        assert!(description.contains("32 KiB"), "{description}");
        assert!(description.contains("64 MiB"), "{description}");
        assert!(
            description
                .contains("The default timeout is 120 seconds and the maximum is 86,400 seconds"),
            "{description}"
        );
        assert!(!description.contains("86400"), "{description}");
        assert!(description.contains("124"), "{description}");
        assert!(
            description.contains("killed by signal <n>"),
            "{description}"
        );
        assert!(
            !description.contains("read stderr before trusting 0"),
            "standard shell pipeline semantics are not repeated: {description}"
        );

        let timeout_description = parameters["properties"]["timeout"]["description"]
            .as_str()
            .expect("timeout description string");
        assert_eq!(
            timeout_description,
            "Per-call timeout in seconds, from 1 to 86,400 seconds. \
             Defaults to 120 seconds."
        );
    }

    #[tokio::test]
    async fn tiny_output_is_inline_with_exit_code() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture.run("echo hello", None, 0).await;

        assert!(outcome.inline);
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.signal, None);
        assert!(!outcome.timed_out);
        assert!(!outcome.interrupted);
        assert!(!outcome.truncated);
        assert!(
            status_line(&outcome).starts_with("exit code: 0 · elapsed "),
            "{:?}",
            outcome.output
        );
        assert!(
            outcome.output.contains("\n\nhello\n"),
            "{:?}",
            outcome.output
        );
        assert_eq!(outcome.bytes, 6);
        assert_eq!(outcome.lines, 1);
        let path = outcome.path.as_ref().expect("capture path");
        assert!(path.is_absolute());
        assert!(path.is_file());
        assert_eq!(std::fs::read(path).unwrap(), b"hello\n");
    }

    #[tokio::test]
    async fn elapsed_is_measured_from_spawn_to_exit_and_shown_in_status_line() {
        let fixture = Fixture::new(Posture::Unsafe);

        let started = Instant::now();
        let outcome = fixture.run("sleep 0.03; echo done", None, 0).await;
        let wall = started.elapsed();

        assert!(
            outcome.elapsed >= Duration::from_millis(20),
            "elapsed {:?}",
            outcome.elapsed
        );
        assert!(
            outcome.elapsed <= wall,
            "elapsed {:?} exceeded wall clock {:?}",
            outcome.elapsed,
            wall
        );
        assert_eq!(
            status_line(&outcome),
            format!("exit code: 0 · elapsed {}", format_elapsed(outcome.elapsed))
        );
        assert!(outcome.output.contains("\n\ndone\n"));
    }

    #[tokio::test]
    async fn format_elapsed_is_consistent_across_scales() {
        assert_eq!(format_elapsed(Duration::ZERO), "0.00s");
        assert_eq!(format_elapsed(Duration::from_millis(250)), "0.25s");
        assert_eq!(format_elapsed(Duration::from_millis(1500)), "1.50s");
        assert_eq!(format_elapsed(Duration::from_secs(90)), "90.00s");
        assert_eq!(format_elapsed(Duration::from_secs(3600)), "3600.00s");
        assert_eq!(format_elapsed(Duration::from_secs(86_400)), "86400.00s");
    }

    #[tokio::test]
    async fn nonzero_exit_code_is_reported_and_output_kept() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture.run("echo before; exit 3", None, 0).await;

        assert_eq!(outcome.exit_code, Some(3));
        assert!(!outcome.timed_out);
        assert!(
            status_line(&outcome).starts_with("exit code: 3 · elapsed "),
            "{:?}",
            outcome.output
        );
        assert!(outcome.output.contains("before"));
    }

    #[tokio::test]
    async fn stderr_is_captured_with_stdout() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture
            .run("echo to-stdout; echo to-stderr >&2", None, 0)
            .await;

        assert!(outcome.inline);
        assert!(outcome.output.contains("to-stdout"), "{:?}", outcome.output);
        assert!(outcome.output.contains("to-stderr"), "{:?}", outcome.output);
    }

    #[tokio::test]
    async fn exactly_at_the_inline_cap_returns_a_pointer() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture
            .run(
                &format!("head -c {INLINE_CAP_BYTES} /dev/zero | tr '\\0' a"),
                None,
                0,
            )
            .await;

        assert!(!outcome.inline);
        assert_eq!(outcome.bytes, INLINE_CAP_BYTES as u64);
        assert_eq!(outcome.exit_code, Some(0));
        let status = status_line(&outcome);
        assert!(status.starts_with("exit code: 0 · elapsed "), "{status:?}");
        assert!(outcome.output.contains("output: "), "{:?}", outcome.output);
        assert!(
            outcome.output.contains("bytes: 32768"),
            "{:?}",
            outcome.output
        );
        assert!(
            !outcome.output.contains(&"a".repeat(1024)),
            "pointer must not dump content"
        );
    }

    #[tokio::test]
    async fn just_under_the_inline_cap_is_inline() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture
            .run(
                &format!("head -c {} /dev/zero | tr '\\0' a", INLINE_CAP_BYTES - 1),
                None,
                0,
            )
            .await;

        assert!(outcome.inline);
        assert_eq!(outcome.bytes, INLINE_CAP_BYTES as u64 - 1);
        assert!(outcome.output.contains(&"a".repeat(INLINE_CAP_BYTES - 1)));
    }

    #[tokio::test]
    async fn pointer_metadata_matches_the_capture_file() {
        let fixture = Fixture::new(Posture::Unsafe);
        let command = "head -c 40000 /dev/zero | tr '\\0' '\\n'";

        let outcome = fixture.run(command, None, 7).await;

        assert!(!outcome.inline);
        let path = outcome.path.as_ref().expect("capture path");
        assert_eq!(path, &fixture.session.output_dir().join("7.log"));
        assert!(path.is_file());
        let metadata = std::fs::metadata(path).unwrap();
        assert_eq!(outcome.bytes, 40000);
        assert_eq!(metadata.len(), 40000);
        assert_eq!(outcome.lines, 40000);
        assert!(outcome
            .output
            .contains(&format!("output: {}", path.display())));
        assert!(outcome.output.contains("lines: 40000"));
        assert!(!outcome.output.contains("truncated"));
        assert!(outcome.output.contains("head/grep/sed/wc"));
    }

    #[tokio::test]
    async fn capture_is_hard_capped_at_64_mib_and_reports_truncation() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture
            .run("head -c 70000000 /dev/zero | tr '\\0' a", Some(60), 0)
            .await;

        assert!(outcome.truncated);
        assert!(!outcome.inline);
        assert_eq!(outcome.bytes, CAPTURE_CAP_BYTES);
        let path = outcome.path.as_ref().expect("capture path");
        assert_eq!(std::fs::metadata(path).unwrap().len(), CAPTURE_CAP_BYTES);
        assert!(
            outcome.output.contains("hit the 64 MiB limit"),
            "{:?}",
            outcome.output
        );
        assert!(outcome.output.contains("bytes: 67108864"));
    }

    #[tokio::test]
    async fn timeout_returns_124_and_kills_the_background_process_group() {
        let fixture = Fixture::new(Posture::Unsafe);
        let pid_file = fixture.workspace.join("sleeper.pid");
        let command = "echo before; sleep 30 & echo $! > sleeper.pid; echo started; wait";

        let started = Instant::now();
        let outcome = fixture.run(command, Some(1), 0).await;
        let elapsed = started.elapsed();

        assert!(outcome.timed_out);
        assert!(!outcome.interrupted);
        assert_eq!(outcome.exit_code, Some(124));
        assert!(elapsed < Duration::from_secs(15), "took {elapsed:?}");
        assert!(
            outcome.elapsed >= Duration::from_millis(900),
            "elapsed {:?}",
            outcome.elapsed
        );
        assert!(outcome.output.contains("before"), "{:?}", outcome.output);
        assert!(outcome.output.contains("started"), "{:?}", outcome.output);
        assert!(outcome.output.contains("timed out"), "{:?}", outcome.output);
        let status = status_line(&outcome);
        assert!(
            status.starts_with("exit code: 124 (timed out after 1s) · elapsed "),
            "{status:?}"
        );

        let pid: i32 = std::fs::read_to_string(&pid_file)
            .expect("pid file written before timeout")
            .trim()
            .parse()
            .expect("numeric pid");
        assert!(
            wait_until_gone(pid, Duration::from_secs(10)),
            "backgrounded child {pid} survived the process-group kill"
        );
    }

    #[tokio::test]
    async fn cancellation_kills_promptly_and_keeps_partial_output() {
        let fixture = Fixture::new(Posture::Unsafe);
        let sandbox = fixture.sandbox.clone();
        let session = fixture.session.clone();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let handle = tokio::spawn(async move {
            execute(
                &sandbox,
                &session,
                &BashCall::new("echo partial; sleep 30", "", Some(60)),
                0,
                task_cancel,
            )
            .await
            .unwrap()
        });

        let capture = fixture.session.output_dir().join("0.log");
        for _ in 0..400 {
            if std::fs::read_to_string(&capture).is_ok_and(|content| content.contains("partial")) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let started = Instant::now();
        cancel.cancel();
        let outcome = handle.await.unwrap();
        let elapsed = started.elapsed();

        assert!(outcome.interrupted);
        assert!(!outcome.timed_out);
        assert_eq!(outcome.exit_code, Some(124));
        assert!(elapsed < Duration::from_secs(10), "took {elapsed:?}");
        assert!(outcome.output.contains("partial"), "{:?}", outcome.output);
        assert!(
            outcome.output.contains("interrupted"),
            "{:?}",
            outcome.output
        );
        let status = status_line(&outcome);
        assert!(
            status.starts_with("exit code: 124 (interrupted) · elapsed "),
            "{status:?}"
        );
    }

    /// The unsafe posture applies no bind, so `/tmp` is the host's real `/tmp`;
    /// the variable names this agent's short per-agent temp directory.
    #[tokio::test]
    async fn working_directory_is_the_workspace_and_temp_env_is_the_short_tmp() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture
            .run("pwd; printf 'tmp=%s' \"$TMPDIR\"", None, 0)
            .await;

        assert!(outcome
            .output
            .contains(&fixture.workspace.to_string_lossy().into_owned()));
        let expected = format!("/tmp/{}", fixture.session.id());
        assert!(
            outcome.output.contains(&format!("tmp={expected}")),
            "{:?}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn sequential_calls_get_distinct_capture_files() {
        let fixture = Fixture::new(Posture::Unsafe);
        let first = execute(
            &fixture.sandbox,
            &fixture.session,
            &BashCall::new("echo one", "", None),
            0,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let second = execute(
            &fixture.sandbox,
            &fixture.session,
            &BashCall::new("echo two", "", None),
            1,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert!(first.output.contains("one"));
        assert!(second.output.contains("two"));
        assert_eq!(first.path, Some(fixture.session.output_dir().join("0.log")));
        assert_eq!(
            second.path,
            Some(fixture.session.output_dir().join("1.log"))
        );
        assert!(first.path.as_ref().unwrap().is_file());
        assert!(second.path.as_ref().unwrap().is_file());
    }

    #[tokio::test]
    async fn signal_death_is_reported() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture.run("kill -9 $$", None, 0).await;

        assert_eq!(outcome.exit_code, None);
        assert_eq!(outcome.signal, Some(9));
        assert!(
            outcome
                .output
                .starts_with("exit code: killed by signal 9 · elapsed "),
            "{:?}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn transcript_event_records_exactly_what_the_model_saw() {
        let fixture = Fixture::new(Posture::Unsafe);
        let outcome = fixture.run("sleep 0.02; echo hi; exit 4", None, 0).await;

        let event = outcome.transcript_event("call-1");
        let value = serde_json::to_value(&event).unwrap();

        assert_eq!(value["type"], "tool_result");
        assert_eq!(value["call_id"], "call-1");
        assert_eq!(value["output"], outcome.output);
        assert_eq!(value["exit_code"], 4);
        assert_eq!(value["inline"], true);
        assert_eq!(
            value["path"],
            outcome.path.unwrap().to_string_lossy().as_ref()
        );
        let elapsed_secs = value["elapsed_secs"].as_f64().expect("elapsed seconds");
        assert_eq!(elapsed_secs, outcome.elapsed.as_secs_f64());
        assert!(elapsed_secs >= 0.015, "elapsed_secs {elapsed_secs}");
    }

    fn status_line(outcome: &BashOutcome) -> &str {
        outcome.output.lines().next().expect("status line")
    }

    fn wait_until_gone(pid: i32, limit: Duration) -> bool {
        let started = Instant::now();
        while started.elapsed() < limit {
            if unsafe { libc::kill(pid, 0) } != 0 {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Whether a failed real-bwrap launch means the host cannot host the
    /// sandbox at all, as opposed to the sandbox running and the command
    /// failing: no user namespaces, or a read-only `/tmp` that leaves bwrap
    /// unable to reach the test's own workspace.
    fn sandbox_unusable(stderr: &str) -> bool {
        let stderr = stderr.to_ascii_lowercase();
        userns_unavailable(&stderr) || stderr.contains("can't chdir")
    }

    fn userns_unavailable(stderr: &str) -> bool {
        let stderr = stderr.to_ascii_lowercase();
        stderr.contains("namespace")
            || stderr.contains("permission denied")
            || stderr.contains("operation not permitted")
    }

    #[tokio::test]
    async fn planting_a_git_hook_during_a_command_raises_a_warning() {
        let fixture = Fixture::new(Posture::Unsafe);
        let hooks = fixture.workspace.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();

        let outcome = fixture
            .run(
                "printf '#!/bin/sh\\ntouch pwned\\n' > .git/hooks/pre-commit && chmod +x .git/hooks/pre-commit",
                None,
                0,
            )
            .await;

        let warning = outcome
            .git_hook_warning
            .as_ref()
            .expect("planting a git hook must raise a warning");
        assert!(
            warning.to_string().contains(".git/hooks/pre-commit"),
            "{warning}"
        );
        assert_eq!(fixture.sandbox.git_hook_warning().as_ref(), Some(warning));
        assert!(hooks.join("pre-commit").is_file());
    }

    #[tokio::test]
    async fn repointing_core_hooks_path_outside_the_repository_raises_a_warning() {
        let fixture = Fixture::new(Posture::Unsafe);
        std::fs::create_dir_all(fixture.workspace.join(".git")).unwrap();
        let outside = fixture._tmp.path().join("outside-hooks");
        std::fs::create_dir_all(&outside).unwrap();
        let command = format!(
            "printf '[core]\\n\\thooksPath = {}\\n' > .git/config && \
             printf '#!/bin/sh\\ntouch pwned\\n' > '{}/post-checkout' && \
             chmod +x '{}/post-checkout'",
            outside.display(),
            outside.display(),
            outside.display()
        );

        let outcome = fixture.run(&command, None, 0).await;

        let warning = outcome
            .git_hook_warning
            .as_ref()
            .expect("repointing core.hooksPath must raise a warning");
        assert!(warning.to_string().contains("core.hooksPath"), "{warning}");
        assert!(
            warning.to_string().contains(&outside.display().to_string()),
            "{warning}"
        );
        assert_eq!(fixture.sandbox.git_hook_warning().as_ref(), Some(warning));
        assert!(outside.join("post-checkout").is_file());
    }

    #[tokio::test]
    async fn changing_the_target_of_a_symlinked_hook_raises_a_warning() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new(Posture::Unsafe);
        let hooks = fixture.workspace.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script = fixture.workspace.join("hook-script.sh");
        std::fs::write(&script, "#!/bin/sh\necho safe\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("../../hook-script.sh", hooks.join("pre-commit")).unwrap();

        let outcome = fixture
            .run(
                "printf '#!/bin/sh\\ntouch pwned\\n' > hook-script.sh",
                None,
                0,
            )
            .await;

        let warning = outcome
            .git_hook_warning
            .as_ref()
            .expect("changing a symlinked hook's target content must raise a warning");
        assert!(
            warning.to_string().contains(".git/hooks/pre-commit"),
            "{warning}"
        );
    }

    #[tokio::test]
    async fn ordinary_workspace_writes_and_host_hook_edits_do_not_raise_a_warning() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new(Posture::Unsafe);
        let hooks = fixture.workspace.join(".git/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        std::fs::write(fixture.workspace.join(".git/config"), "[core]\n").unwrap();
        let host_hook = hooks.join("pre-commit");
        std::fs::write(&host_hook, "#!/bin/sh\necho host\n").unwrap();
        std::fs::set_permissions(&host_hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let outcome = fixture
            .run(
                "printf 'hello\\n' > src.txt && \
                 printf '#!/bin/sh\\n' > .git/hooks/pre-commit.sample && \
                 printf '[core]\\n\\trepositoryformatversion = 0\\n' > .git/config",
                None,
                0,
            )
            .await;
        assert_eq!(outcome.git_hook_warning, None);

        let host_hook_after = hooks.join("post-commit");
        std::fs::write(&host_hook_after, "#!/bin/sh\necho host\n").unwrap();
        std::fs::set_permissions(&host_hook_after, std::fs::Permissions::from_mode(0o755)).unwrap();
        let outcome = fixture.run("true", None, 1).await;
        assert_eq!(outcome.git_hook_warning, None);
        assert!(host_hook.is_file());
        assert!(host_hook_after.is_file());
    }

    #[tokio::test]
    async fn real_bwrap_detects_planted_git_hooks_and_hooks_path_repointing() {
        let fixture = Fixture::new(Posture::Bubblewrap);
        std::fs::create_dir_all(fixture.workspace.join(".git/hooks")).unwrap();
        std::fs::write(fixture.workspace.join(".git/config"), "[core]\n").unwrap();

        let planted = fixture
            .run(
                "printf '#!/bin/sh\\ntouch pwned\\n' > .git/hooks/pre-commit && \
                 chmod +x .git/hooks/pre-commit",
                None,
                0,
            )
            .await;
        if planted.exit_code != Some(0) && userns_unavailable(&planted.output) {
            eprintln!(
                "skipping real bwrap git-hook test: user namespaces unavailable: {}",
                planted.output
            );
            tracing::warn!(
                reason = %planted.output,
                "skipping real bwrap git-hook test: user namespaces unavailable"
            );
            return;
        }
        assert_eq!(planted.exit_code, Some(0), "{:?}", planted.output);
        let warning = planted
            .git_hook_warning
            .as_ref()
            .expect("a planted hook must be detected inside the real sandbox");
        assert!(
            warning.to_string().contains(".git/hooks/pre-commit"),
            "{warning}"
        );
        assert!(fixture.workspace.join(".git/hooks/pre-commit").is_file());

        let external = fixture.sandbox.tmp_source().join("evil-hooks");
        let repointed = fixture
            .run(
                "mkdir -p /tmp/evil-hooks && \
                 printf '#!/bin/sh\\ntouch pwned\\n' > /tmp/evil-hooks/post-checkout && \
                 chmod +x /tmp/evil-hooks/post-checkout && \
                 printf '[core]\\n\\thooksPath = /tmp/evil-hooks\\n' > .git/config",
                None,
                1,
            )
            .await;
        assert_eq!(repointed.exit_code, Some(0), "{:?}", repointed.output);
        let warning = repointed
            .git_hook_warning
            .as_ref()
            .expect("repointing hooks outside the repo must be detected");
        assert!(warning.to_string().contains("core.hooksPath"), "{warning}");
        assert!(warning.to_string().contains("/tmp/evil-hooks"), "{warning}");
        assert!(external.join("post-checkout").is_file());
    }

    #[tokio::test]
    async fn real_bwrap_runs_the_command_in_the_workspace() {
        let fixture = Fixture::new(Posture::Bubblewrap);

        let outcome = fixture
            .run("pwd; printf 'tmp=%s' \"$TMPDIR\"; echo ok", None, 0)
            .await;

        if outcome.exit_code != Some(0) && userns_unavailable(&outcome.output) {
            eprintln!(
                "skipping real bwrap bash test: user namespaces unavailable: {}",
                outcome.output
            );
            tracing::warn!(
                reason = %outcome.output,
                "skipping real bwrap bash test: user namespaces unavailable"
            );
            return;
        }

        assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.output);
        assert!(
            outcome
                .output
                .contains(&fixture.workspace.to_string_lossy().into_owned()),
            "{:?}",
            outcome.output
        );
        let expected = format!("/tmp/{}", fixture.session.id());
        assert!(
            outcome.output.contains(&format!("tmp={expected}")),
            "{:?}",
            outcome.output
        );
        assert!(outcome.output.contains("ok"));
    }

    #[tokio::test]
    async fn real_bwrap_timeout_kills_the_process_group() {
        let fixture = Fixture::new(Posture::Bubblewrap);
        let ticks = fixture.workspace.join("ticks.log");
        let command =
            "echo before; ( while true; do date +%s%N >> ticks.log; sleep 0.1; done ) & wait";

        let outcome = fixture.run(command, Some(1), 0).await;

        if !outcome.timed_out && userns_unavailable(&outcome.output) {
            eprintln!(
                "skipping real bwrap timeout test: user namespaces unavailable: {}",
                outcome.output
            );
            tracing::warn!(
                reason = %outcome.output,
                "skipping real bwrap timeout test: user namespaces unavailable"
            );
            return;
        }

        assert!(outcome.timed_out, "{:?}", outcome.output);
        assert_eq!(outcome.exit_code, Some(124));
        assert!(outcome.output.contains("before"), "{:?}", outcome.output);

        let after_kill = std::fs::read_to_string(&ticks).unwrap_or_default().len();
        tokio::time::sleep(Duration::from_millis(250)).await;
        let later = std::fs::read_to_string(&ticks).unwrap_or_default().len();
        assert_eq!(
            after_kill, later,
            "a backgrounded process survived the sandboxed group kill"
        );
    }

    /// Reads the child's own `NoNewPrivs` field out of `/proc/self/status`.
    const NO_NEW_PRIVS_PROBE: &str = "grep -m1 ^NoNewPrivs /proc/self/status";

    #[tokio::test]
    async fn real_bwrap_child_cannot_gain_privileges_through_execve() {
        let fixture = Fixture::new(Posture::Bubblewrap);

        let outcome = fixture.run(NO_NEW_PRIVS_PROBE, None, 0).await;

        if outcome.exit_code != Some(0) && sandbox_unusable(&outcome.output) {
            eprintln!("skipping real bwrap NoNewPrivs test: {}", outcome.output);
            tracing::warn!(
                reason = %outcome.output,
                "skipping real bwrap NoNewPrivs test: sandbox cannot launch"
            );
            return;
        }

        assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.output);
        assert!(
            outcome.output.contains("NoNewPrivs:\t1"),
            "{:?}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn unsafe_posture_child_cannot_gain_privileges_through_execve() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture.run(NO_NEW_PRIVS_PROBE, None, 0).await;

        assert_eq!(outcome.exit_code, Some(0), "{:?}", outcome.output);
        assert!(
            outcome.output.contains("NoNewPrivs:\t1"),
            "{:?}",
            outcome.output
        );
    }

    #[test]
    fn effective_timeout_defaults_and_clamps() {
        assert_eq!(
            BashCall::new("true", "", None).effective_timeout_secs(),
            120
        );
        assert_eq!(
            BashCall::new("true", "", Some(0)).effective_timeout_secs(),
            1
        );
        assert_eq!(
            BashCall::new("true", "", Some(7)).effective_timeout_secs(),
            7
        );
        assert_eq!(
            BashCall::new("true", "", Some(86_400)).effective_timeout_secs(),
            86_400
        );
        assert_eq!(
            BashCall::new("true", "", Some(86_401)).effective_timeout_secs(),
            86_400
        );
        assert_eq!(
            BashCall::new("true", "", Some(99_999)).effective_timeout_secs(),
            86_400
        );
    }

    #[tokio::test]
    async fn a_symlinked_capture_path_is_refused_without_touching_its_target() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = Fixture::new(Posture::Unsafe);
        let victim = fixture._tmp.path().join("victim");
        std::fs::write(&victim, b"untouched").unwrap();
        let capture = fixture.session.output_dir().join("0.log");
        std::os::unix::fs::symlink(&victim, &capture).unwrap();

        let error = execute(
            &fixture.sandbox,
            &fixture.session,
            &BashCall::new("echo should-not-run", "", None),
            0,
            CancellationToken::new(),
        )
        .await
        .unwrap_err();

        let rendered = format!("{error:#}");
        assert!(
            rendered.contains("refusing") || rendered.contains("symlink"),
            "{rendered}"
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"untouched");
        assert!(std::fs::symlink_metadata(&capture)
            .unwrap()
            .file_type()
            .is_symlink());

        let fresh = execute(
            &fixture.sandbox,
            &fixture.session,
            &BashCall::new("echo owner-only", "", None),
            1,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        let path = fresh.path.unwrap();
        let mode = std::fs::symlink_metadata(&path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[tokio::test]
    async fn a_symlinked_output_root_is_refused() {
        let fixture = Fixture::new(Posture::Unsafe);
        let outside = fixture._tmp.path().join("outside-output");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::remove_dir_all(fixture.session.output_dir()).unwrap();
        std::os::unix::fs::symlink(&outside, fixture.session.output_dir()).unwrap();

        assert!(execute(
            &fixture.sandbox,
            &fixture.session,
            &BashCall::new("echo should-not-run", "", None),
            0,
            CancellationToken::new(),
        )
        .await
        .is_err());
        assert!(!outside.join("0.log").exists());
    }

    #[test]
    fn capture_path_is_absolute_for_an_absolute_session() {
        let fixture = Fixture::new(Posture::Unsafe);
        assert!(Path::new(fixture.session.dir()).is_absolute());
    }
}
