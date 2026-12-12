//! `bash` tool schema, execution, and output capture (ticket #6).
//!
//! # What the model sees
//!
//! Every call runs through [`Sandbox::command`], so the working directory is
//! always the workspace and the environment is the sandbox allowlist (or the
//! user's environment under `--yolo-unsafe`). stdout and stderr share one pipe
//! and are captured together into `<session>/output/<seq>.log`, preserving the
//! order in which the child wrote them.
//!
//! The capture file is hard-capped at [`CAPTURE_CAP_BYTES`] (64 MiB). Once the
//! cap is reached Brokk stops writing but keeps draining the pipe, so the child
//! is never blocked; [`BashOutcome::truncated`] records that output was lost.
//!
//! Results are formatted at one of two sizes:
//!
//! - Under [`INLINE_CAP_BYTES`] (32 KiB) the captured text is returned inline:
//!
//!   ```text
//!   exit code: 0
//!
//!   hello
//!   ```
//!
//! - At or over 32 KiB the model gets a pointer instead of the bytes:
//!
//!   ```text
//!   exit code: 0
//!   output: /home/u/.local/state/brokk/sessions/<id>/output/3.log
//!   bytes: 40000
//!   lines: 120
//!   truncated: false
//!   hint: output is large; inspect it with head/grep/sed/wc — do not cat the whole file.
//!   ```
//!
//! A signal death (not caused by Brokk) is reported as
//! `exit code: killed by signal <n>`. A timeout or interruption is reported as
//! `exit code: 124` with `timed_out`/`interrupted` set on the outcome.
//!
//! `lines` counts `\n` bytes in the captured text; a trailing partial line is
//! not counted. `bytes` is the number of bytes written to the capture file
//! (hence at most the 64 MiB cap).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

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
/// Exactly one function named `bash`, with a required `command` string and an
/// optional per-call `timeout` in seconds. The description is the model's only
/// documentation of cwd, capture, timeouts, and exit codes.
pub fn tool_definition() -> serde_json::Value {
    serde_json::json!({
        "type": "function",
        "function": {
            "name": "bash",
            "description": "Run a bash command. The working directory is the workspace. \
    stdout and stderr are captured together; output under 32 KiB is returned inline, \
    larger output is saved to a file and returned as a path plus metadata (inspect it \
    with head/grep/sed/wc). Output capture is hard-capped at 64 MiB; beyond that the \
    result is marked truncated. The default timeout is 120 seconds and the maximum is \
    3600 seconds; a timeout kills the whole process group and reports exit code 124. \
    Exit codes are reported to you (0 success, non-zero failure); a process killed by \
    a signal is reported as 'killed by signal <n>'.",
            "parameters": {
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "The bash command to execute."
                    },
                    "timeout": {
                        "type": "integer",
                        "description": "Per-call timeout in seconds (1-3600). Defaults to 120.",
                        "minimum": 1,
                        "maximum": MAX_TIMEOUT_SECS
                    }
                },
                "required": ["command"],
                "additionalProperties": false
            }
        }
    })
}

/// One model-issued `bash` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BashCall {
    /// The bash command to run.
    pub command: String,
    /// Optional per-call timeout in seconds; clamped to `1..=3600`.
    pub timeout: Option<u64>,
}

impl BashCall {
    /// Builds a call from a command and optional timeout.
    pub fn new(command: impl Into<String>, timeout: Option<u64>) -> Self {
        Self {
            command: command.into(),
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
    /// Signal that terminated the process, if any.
    pub signal: Option<i32>,
    /// Inline text or pointer text, exactly as the model sees it.
    pub output: String,
    /// Whether `output` contains the captured bytes inline.
    pub inline: bool,
    /// Capture file path (always present; it is written for every call).
    pub path: Option<PathBuf>,
    /// Bytes written to the capture file.
    pub bytes: u64,
    /// Newline count in the capture file (a trailing partial line is not counted).
    pub lines: u64,
    /// Whether the 64 MiB capture cap was hit.
    pub truncated: bool,
    /// Whether the call was killed because it exceeded its timeout (exit 124).
    pub timed_out: bool,
    /// Whether the call was killed because the turn was cancelled (Esc).
    pub interrupted: bool,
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
        )
    }
}

/// Captured-file statistics.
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
    std::fs::create_dir_all(&output_dir).with_context(|| {
        format!(
            "failed to create session output directory {}",
            output_dir.display()
        )
    })?;
    let path = output_dir.join(format!("{seq}.log"));

    let (read_end, stdout_end, stderr_end) = output_pipe()?;

    let mut command = sandbox.command(&call.command);
    command.stdin(Stdio::null());
    command.stdout(Stdio::from(stdout_end));
    command.stderr(Stdio::from(stderr_end));
    command.kill_on_drop(true);
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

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
    let reader_path = path.clone();
    let reader = tokio::spawn(async move { capture(reader_read, reader_path).await });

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

    let capture = reader
        .await
        .context("output capture task panicked")?
        .context("failed to capture command output")?;

    let signal = exit_status_signal(&status);
    let exit_code = if timed_out || interrupted {
        Some(TIMEOUT_EXIT_CODE)
    } else {
        exit_status_code(&status)
    };

    let inline = capture.bytes < INLINE_CAP_BYTES as u64;
    let status_line = status_line(exit_code, signal, timed_out, interrupted, timeout_secs);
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
    })
}

/// Runs several calls strictly in order, assigning `start_seq + index` to each.
///
/// If the token is already cancelled, no further calls are started. This is the
/// helper the agent loop can use for multiple `bash` tool calls in one turn.
pub async fn execute_sequential(
    sandbox: &Sandbox,
    session: &Session,
    calls: &[BashCall],
    start_seq: usize,
    cancel: CancellationToken,
) -> Result<Vec<BashOutcome>> {
    let mut outcomes = Vec::with_capacity(calls.len());
    for (index, call) in calls.iter().enumerate() {
        if cancel.is_cancelled() {
            break;
        }
        outcomes.push(execute(sandbox, session, call, start_seq + index, cancel.clone()).await?);
    }
    Ok(outcomes)
}

/// Reads the shared stdout/stderr pipe into the capture file until EOF.
///
/// Writing stops at [`CAPTURE_CAP_BYTES`], but the pipe is drained regardless so
/// the child never blocks.
async fn capture(mut read: tokio::fs::File, path: PathBuf) -> std::io::Result<Capture> {
    let mut out = tokio::fs::File::create(&path).await?;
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
) -> String {
    if interrupted {
        format!("exit code: {TIMEOUT_EXIT_CODE} (interrupted)")
    } else if timed_out {
        format!("exit code: {TIMEOUT_EXIT_CODE} (timed out after {timeout_secs}s)")
    } else if let Some(signal) = signal {
        format!("exit code: killed by signal {signal}")
    } else if let Some(code) = exit_code {
        format!("exit code: {code}")
    } else {
        "exit code: unknown".to_string()
    }
}

fn pointer_text(
    status_line: &str,
    path: &std::path::Path,
    bytes: u64,
    lines: u64,
    truncated: bool,
) -> String {
    format!(
        "{status_line}\n\
         output: {}\n\
         bytes: {bytes}\n\
         lines: {lines}\n\
         truncated: {truncated}\n\
         hint: output is large; inspect it with head/grep/sed/wc — do not cat the whole file.",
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
                Sandbox::with_brokk_exe(&config, &workspace, session.dir(), posture, &exe).unwrap();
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
                &BashCall::new(command, timeout),
                seq,
                CancellationToken::new(),
            )
            .await
            .unwrap()
        }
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
        assert_eq!(parameters["required"], serde_json::json!(["command"]));
        assert_eq!(parameters["additionalProperties"], false);

        let description = definition["function"]["description"]
            .as_str()
            .expect("description string");
        assert!(description.contains("workspace"), "{description}");
        assert!(description.contains("120"), "{description}");
        assert!(description.contains("3600"), "{description}");
        assert!(description.contains("124"), "{description}");
        assert!(description.contains("signal"), "{description}");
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
            outcome.output.starts_with("exit code: 0\n\n"),
            "{:?}",
            outcome.output
        );
        assert!(outcome.output.contains("hello"), "{:?}", outcome.output);
        assert_eq!(outcome.bytes, 6);
        assert_eq!(outcome.lines, 1);
        let path = outcome.path.as_ref().expect("capture path");
        assert!(path.is_absolute());
        assert!(path.is_file());
        assert_eq!(std::fs::read(path).unwrap(), b"hello\n");
    }

    #[tokio::test]
    async fn nonzero_exit_code_is_reported_and_output_kept() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture.run("echo before; exit 3", None, 0).await;

        assert_eq!(outcome.exit_code, Some(3));
        assert!(!outcome.timed_out);
        assert!(
            outcome.output.starts_with("exit code: 3\n\n"),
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
        assert!(outcome.output.contains("truncated: false"));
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
            outcome.output.contains("truncated: true"),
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
        assert!(outcome.output.contains("before"), "{:?}", outcome.output);
        assert!(outcome.output.contains("started"), "{:?}", outcome.output);
        assert!(outcome.output.contains("timed out"), "{:?}", outcome.output);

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
                &BashCall::new("echo partial; sleep 30", Some(60)),
                0,
                task_cancel,
            )
            .await
            .unwrap()
        });

        tokio::time::sleep(Duration::from_millis(300)).await;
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
    }

    #[tokio::test]
    async fn working_directory_is_the_workspace_and_temp_env_is_the_session() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture
            .run("pwd; printf 'tmp=%s' \"$TMPDIR\"", None, 0)
            .await;

        assert!(outcome
            .output
            .contains(&fixture.workspace.to_string_lossy().into_owned()));
        assert!(
            outcome
                .output
                .contains(&format!("tmp={}", fixture.session.dir().display())),
            "{:?}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn sequential_calls_run_in_order_with_distinct_capture_files() {
        let fixture = Fixture::new(Posture::Unsafe);
        let calls = vec![
            BashCall::new("echo one", None),
            BashCall::new("echo two", None),
        ];

        let outcomes = execute_sequential(
            &fixture.sandbox,
            &fixture.session,
            &calls,
            0,
            CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].output.contains("one"));
        assert!(outcomes[1].output.contains("two"));
        assert_eq!(
            outcomes[0].path,
            Some(fixture.session.output_dir().join("0.log"))
        );
        assert_eq!(
            outcomes[1].path,
            Some(fixture.session.output_dir().join("1.log"))
        );
        assert!(outcomes[0].path.as_ref().unwrap().is_file());
        assert!(outcomes[1].path.as_ref().unwrap().is_file());
    }

    #[tokio::test]
    async fn signal_death_is_reported() {
        let fixture = Fixture::new(Posture::Unsafe);

        let outcome = fixture.run("kill -9 $$", None, 0).await;

        assert_eq!(outcome.exit_code, None);
        assert_eq!(outcome.signal, Some(9));
        assert!(
            outcome.output.starts_with("exit code: killed by signal 9"),
            "{:?}",
            outcome.output
        );
    }

    #[tokio::test]
    async fn transcript_event_records_exactly_what_the_model_saw() {
        let fixture = Fixture::new(Posture::Unsafe);
        let outcome = fixture.run("echo hi; exit 4", None, 0).await;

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

    fn userns_unavailable(stderr: &str) -> bool {
        let stderr = stderr.to_ascii_lowercase();
        stderr.contains("namespace")
            || stderr.contains("permission denied")
            || stderr.contains("operation not permitted")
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
        assert!(
            outcome
                .output
                .contains(&format!("tmp={}", fixture.session.dir().display())),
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
            return;
        }

        assert!(outcome.timed_out, "{:?}", outcome.output);
        assert_eq!(outcome.exit_code, Some(124));
        assert!(outcome.output.contains("before"), "{:?}", outcome.output);

        let after_kill = std::fs::read_to_string(&ticks).unwrap_or_default().len();
        tokio::time::sleep(Duration::from_millis(700)).await;
        let later = std::fs::read_to_string(&ticks).unwrap_or_default().len();
        assert_eq!(
            after_kill, later,
            "a backgrounded process survived the sandboxed group kill"
        );
    }

    #[test]
    fn effective_timeout_defaults_and_clamps() {
        assert_eq!(BashCall::new("true", None).effective_timeout_secs(), 120);
        assert_eq!(BashCall::new("true", Some(0)).effective_timeout_secs(), 1);
        assert_eq!(BashCall::new("true", Some(7)).effective_timeout_secs(), 7);
        assert_eq!(
            BashCall::new("true", Some(99_999)).effective_timeout_secs(),
            3600
        );
    }

    #[test]
    fn capture_path_is_absolute_for_an_absolute_session() {
        let fixture = Fixture::new(Posture::Unsafe);
        assert!(Path::new(fixture.session.dir()).is_absolute());
    }
}
