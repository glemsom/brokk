use super::*;
use crate::config::SandboxConfig;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;

struct Fixture {
    _tmp: tempfile::TempDir,
    workspace: PathBuf,
    session_tmp: PathBuf,
    scratch_tmp: PathBuf,
    extras: PathBuf,
    brokk_exe: PathBuf,
    bin: PathBuf,
    config: Config,
    /// Fake host `/etc/ssh` source for the shadow copy; never the real
    /// machine's configs.
    host_etc_ssh: PathBuf,
    /// Fake host `~/.ssh` source for the key-hiding shadow; never the real
    /// machine's key material.
    host_ssh_dir: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let workspace = tmp.path().join("workspace");
        let session_tmp = tmp.path().join("session");
        let scratch_tmp = tmp.path().join("scratch");
        let extras = tmp.path().join("extras");
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&session_tmp).unwrap();
        fs::create_dir_all(&scratch_tmp).unwrap();
        fs::create_dir_all(&bin).unwrap();

        for tool in ["bwrap", "bash"] {
            fake_executable(&bin.join(tool));
        }
        let brokk_exe = tmp.path().join("brokk");
        fake_executable(&brokk_exe);

        // Fake host /etc/ssh: a config, a symlinked config.d entry (the
        // stock systemd shape), and a host key that must never be copied.
        let host_etc_ssh = tmp.path().join("host-etc-ssh");
        fs::create_dir_all(host_etc_ssh.join("ssh_config.d")).unwrap();
        fs::write(host_etc_ssh.join("ssh_config"), "Host *.test\n").unwrap();
        fs::write(tmp.path().join("proxy.conf"), "ProxyCommand true\n").unwrap();
        std::os::unix::fs::symlink(
            tmp.path().join("proxy.conf"),
            host_etc_ssh.join("ssh_config.d/10-proxy.conf"),
        )
        .unwrap();
        fs::write(host_etc_ssh.join("ssh_host_ed25519_key"), "SECRET\n").unwrap();

        // Fake host ~/.ssh: the non-secret files plus a private key and a
        // subdirectory that must never reach the sandbox.
        let host_ssh_dir = tmp.path().join("home-ssh");
        fs::create_dir_all(host_ssh_dir.join("sockets")).unwrap();
        fs::write(host_ssh_dir.join("config"), "Host *.test\n").unwrap();
        fs::write(
            host_ssh_dir.join("known_hosts"),
            "example.test ssh-ed25519 AAAA\n",
        )
        .unwrap();
        fs::write(
            host_ssh_dir.join("id_ed25519.pub"),
            "ssh-ed25519 AAAA tester\n",
        )
        .unwrap();
        fs::write(host_ssh_dir.join("id_ed25519"), "SECRET KEY\n").unwrap();
        fs::write(host_ssh_dir.join("sockets/agent"), "not a file\n").unwrap();

        let config = Config {
            sandbox: SandboxConfig {
                extra_writable_paths: vec![extras.clone()],
                env_allowlist: vec!["ALLOWED_ENV".to_string(), "ABSENT_ENV".to_string()],
                ..Default::default()
            },
            ..Default::default()
        };

        Self {
            _tmp: tmp,
            workspace,
            session_tmp,
            scratch_tmp,
            extras,
            brokk_exe,
            bin,
            config,
            host_etc_ssh,
            host_ssh_dir,
        }
    }

    fn host(&self) -> HashMap<OsString, OsString> {
        [
            ("PATH", self.bin.as_os_str()),
            ("HOME", OsStr::new("/home/tester")),
            ("USER", OsStr::new("tester")),
            ("LANG", OsStr::new("C.UTF-8")),
            ("BROKK_SOCK", OsStr::new("/run/brokk.sock")),
            ("ALLOWED_ENV", OsStr::new("allowed-value")),
            ("OPENAI_API_KEY", OsStr::new("sk-secret-never-in-sandbox")),
        ]
        .into_iter()
        .map(|(key, value)| (OsString::from(key), value.to_os_string()))
        .collect()
    }

    fn sandbox(&self, posture: Posture) -> Sandbox {
        legacy_build_with_etc_ssh(
            &self.config,
            &self.workspace,
            &self.session_tmp,
            &self.scratch_tmp,
            posture,
            &self.brokk_exe,
            &self.host(),
            &self.host_etc_ssh,
            Some(self.host_ssh_dir.as_path()),
        )
        .unwrap()
    }
}

fn fake_executable(path: &Path) {
    fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn window_contains(argv: &[String], window: &[&str]) -> bool {
    argv.windows(window.len()).any(|candidate| {
        candidate
            .iter()
            .map(String::as_str)
            .eq(window.iter().copied())
    })
}

fn env_value<'a>(argv: &'a [String], name: &str) -> Option<&'a str> {
    argv.windows(3)
        .find(|window| window[0] == "--setenv" && window[1] == name)
        .map(|window| window[2].as_str())
}

fn legacy_build(
    config: &Config,
    workspace: &Path,
    session_tmp: &Path,
    tmp_source: &Path,
    posture: Posture,
    brokk_exe: &Path,
    host: &HashMap<OsString, OsString>,
) -> Result<Sandbox> {
    let layout = crate::session::SessionLayout::new(session_tmp).with_scratch(tmp_source);
    Sandbox::build(config, workspace, &layout, posture, brokk_exe, host)
}

#[allow(clippy::too_many_arguments)]
fn legacy_build_with_etc_ssh(
    config: &Config,
    workspace: &Path,
    session_tmp: &Path,
    tmp_source: &Path,
    posture: Posture,
    brokk_exe: &Path,
    host: &HashMap<OsString, OsString>,
    host_etc_ssh: &Path,
    host_ssh_dir: Option<&Path>,
) -> Result<Sandbox> {
    let layout = crate::session::SessionLayout::new(session_tmp).with_scratch(tmp_source);
    Sandbox::build_with_etc_ssh(
        config,
        workspace,
        &layout,
        posture,
        brokk_exe,
        host,
        host_etc_ssh,
        host_ssh_dir,
    )
}

#[test]
fn bubblewrap_binds_the_ssh_config_shadow_read_only() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert!(sandbox.shadows_ssh_config());
    let shadow = fixture.session_tmp.join(SHADOW_ETC_SSH_DIR);
    assert!(
        window_contains(
            &argv,
            &[
                "--ro-bind",
                shadow.to_str().unwrap(),
                SANDBOX_SSH_CONFIG_DIR
            ]
        ),
        "argv: {argv:?}"
    );
    // The shadow dir is a user-owned copy: configs present, the symlink
    // materialized as a regular file, host keys never copied.
    assert!(shadow.join("ssh_config").is_file());
    let materialized = shadow.join("ssh_config.d/10-proxy.conf");
    assert!(materialized.is_file());
    assert!(!materialized
        .symlink_metadata()
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(!shadow.join("ssh_host_ed25519_key").exists());
}

#[test]
fn shadow_ssh_config_can_be_disabled() {
    let mut fixture = Fixture::new();
    fixture.config.sandbox.shadow_ssh_config = false;
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert!(!sandbox.shadows_ssh_config());
    assert!(
        !argv.iter().any(|arg| arg == SANDBOX_SSH_CONFIG_DIR),
        "argv: {argv:?}"
    );
    assert!(!fixture.session_tmp.join(SHADOW_ETC_SSH_DIR).exists());
}

#[test]
fn unsafe_posture_never_builds_the_ssh_config_shadow() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Unsafe);

    assert!(!sandbox.shadows_ssh_config());
}

#[test]
fn writable_paths_are_the_single_source_for_argv_and_description() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let description = sandbox.describe_paths();
    let argv = sandbox.argv("true");

    for mount in sandbox.writable().writable_mounts() {
        let (source, target) = (
            mount.source.to_string_lossy().into_owned(),
            mount.target.to_string_lossy().into_owned(),
        );
        if target == fixture.workspace.to_string_lossy() {
            // The prompt header names the workspace; the writable list omits it.
        } else if target == SANDBOX_TMP {
            assert!(
                description.contains(&format!("- scratch: {SANDBOX_TMP}")),
                "describe_paths missing scratch target: {description}"
            );
        } else {
            assert!(
                description.contains(source.as_str()),
                "describe_paths missing {source}: {description}"
            );
        }
        assert!(
            window_contains(&argv, &["--bind", &source, &target]),
            "argv missing writable mount {mount:?}: {argv:?}"
        );
    }
    assert_eq!(
        description.strip_suffix(&format!("\n{SANDBOX_SSH_KEYS_NOTE}")),
        Some(sandbox.writable().describe().as_str()),
        "the writable description must be intact under the SSH note"
    );
}

#[test]
fn bubblewrap_argv_has_read_only_root_and_required_isolation_flags() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("echo hi");

    assert_eq!(argv[0], fixture.bin.join("bwrap").to_string_lossy());
    assert!(window_contains(&argv, &["--ro-bind", "/", "/"]));
    assert!(window_contains(&argv, &["--unshare-all"]));
    assert!(window_contains(&argv, &["--share-net"]));
    assert!(window_contains(&argv, &["--die-with-parent"]));
    assert!(window_contains(&argv, &["--dev", "/dev"]));
    assert!(!window_contains(&argv, &["--dev-bind", "/dev", "/dev"]));
    assert!(window_contains(&argv, &["--proc", "/proc"]));
    assert!(window_contains(
        &argv,
        &["--chdir", &fixture.workspace.to_string_lossy()]
    ));
    assert!(argv.ends_with(&[
        fixture.bin.join("bash").to_string_lossy().into_owned(),
        "-lc".to_string(),
        "echo hi".to_string(),
    ]));
}

/// `--dev /dev` builds its own tmpfs, so its position is the whole contract:
/// emitted before the read-only root bind, the root bind covers it again and
/// the sandbox sees the host's device nodes and the host's shared `/dev/shm`
/// instead of the private set.
#[test]
fn the_private_device_tree_is_mounted_after_every_bind() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    let device_index = argv
        .windows(2)
        .position(|window| window == ["--dev", "/dev"])
        .expect("--dev /dev");
    let binds_after_device = argv[device_index..]
        .windows(2)
        .filter(|window| matches!(window[0].as_str(), "--ro-bind" | "--bind"))
        .count();
    assert_eq!(
        binds_after_device, 0,
        "a bind after --dev /dev can shadow the private device tree: {argv:?}"
    );
}

#[test]
fn writable_mounts_include_workspace_scratch_and_extras_only() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    for path in [&fixture.workspace, &fixture.extras] {
        let path = path.to_string_lossy().into_owned();
        assert!(
            window_contains(&argv, &["--bind", &path, &path]),
            "missing bind for {path}: {argv:?}"
        );
    }
    let session = fixture.session_tmp.to_string_lossy().into_owned();
    assert!(
        !window_contains(&argv, &["--bind", &session, &session]),
        "the private session directory is still mounted writable: {argv:?}"
    );
    assert!(
        window_contains(
            &argv,
            &[
                "--ro-bind",
                &fixture.session_tmp.join("output").to_string_lossy(),
                &fixture.session_tmp.join("output").to_string_lossy(),
            ]
        ),
        "artifact root is not exposed read-only: {argv:?}"
    );
}

/// `/tmp` is the one writable bind whose source is not its target: a blind
/// hardcoded path gets a short one wherever the session dir lives, and the
/// long session path is never what a sandboxed tool sees.
#[test]
fn the_sandbox_tmp_bind_carries_a_short_target() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert_eq!(
        sandbox.writable().scratch,
        fixture.scratch_tmp,
        "the /tmp source must be the injected host directory"
    );
    assert!(
        window_contains(&argv, &[SANDBOX_TMP]),
        "argv never binds to {SANDBOX_TMP}: {argv:?}"
    );
    let tmp_binds: Vec<&String> = argv
        .windows(3)
        .filter(|window| window[0] == "--bind" && window[2] == SANDBOX_TMP)
        .map(|window| &window[1])
        .collect();
    assert_eq!(
        tmp_binds.len(),
        1,
        "expected exactly one {SANDBOX_TMP} bind: {argv:?}"
    );
    assert_eq!(
        tmp_binds[0].as_str(),
        fixture.scratch_tmp.to_string_lossy().as_ref(),
        "the {SANDBOX_TMP} bind source is not the host scratch dir: {argv:?}"
    );
}

/// The description is model-facing, so `/tmp` is listed by its in-sandbox
/// path only; the host source is an implementation detail.
#[test]
fn the_description_lists_tmp_as_writable_scratch() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let description = sandbox.describe_paths();

    let line = description
        .lines()
        .find(|line| line.starts_with("- scratch:"))
        .unwrap_or_else(|| panic!("description missing scratch line: {description}"));
    assert_eq!(line.trim(), format!("- scratch: {SANDBOX_TMP}"));
    assert!(!description.contains(&fixture.scratch_tmp.to_string_lossy().into_owned()));
}

/// A configured writable path that already is `/tmp` keeps its own bind: two
/// `--bind` windows over one target would leave the first dead, and covering it
/// with the scratch dir would hide the directory the user asked for.
#[test]
fn a_tmp_writable_path_is_not_bound_twice() {
    let writable = WritablePaths {
        workspace: PathBuf::from("/work"),
        extras: vec![PathBuf::from(SANDBOX_TMP)],
        scratch: PathBuf::from("/scratch"),
    };

    let mounts = writable.writable_mounts();
    let tmp_mounts: Vec<&Mount> = mounts
        .iter()
        .filter(|mount| mount.target == Path::new(SANDBOX_TMP))
        .collect();
    assert_eq!(tmp_mounts.len(), 1, "{mounts:?}");
    assert_eq!(tmp_mounts[0].source, PathBuf::from(SANDBOX_TMP));
}

#[test]
fn plain_writable_mounts_keep_workspace_extras_then_tmp_order() {
    let writable = WritablePaths {
        workspace: PathBuf::from("/work"),
        extras: vec![PathBuf::from("/extra")],
        scratch: PathBuf::from("/scratch"),
    };
    let mounts = writable.writable_mounts();
    let targets: Vec<&Path> = mounts.iter().map(|mount| mount.target.as_path()).collect();
    assert_eq!(
        targets,
        [
            Path::new("/work"),
            Path::new("/extra"),
            Path::new(SANDBOX_TMP),
        ]
    );
    assert_eq!(mounts[2].source, PathBuf::from("/scratch"));
}

#[test]
fn a_writable_path_under_tmp_keeps_the_tmp_bind_before_it() {
    let writable = WritablePaths {
        workspace: PathBuf::from("/tmp/project"),
        extras: vec![PathBuf::from("/extra")],
        scratch: PathBuf::from("/scratch"),
    };
    let mounts = writable.writable_mounts();
    let targets: Vec<&Path> = mounts.iter().map(|mount| mount.target.as_path()).collect();
    assert_eq!(
        targets,
        [
            Path::new(SANDBOX_TMP),
            Path::new("/tmp/project"),
            Path::new("/extra"),
        ]
    );
    assert_eq!(mounts[0].source, PathBuf::from("/scratch"));
}

#[test]
fn bubblewrap_with_tmp_writable_creates_the_per_agent_temp_dir_under_host_tmp() {
    let fixture = Fixture::new();
    let name = format!("brokk-test-tmp-writable-{}", uuid::Uuid::now_v7());
    let session_tmp = fixture._tmp.path().join(&name);
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths = vec![PathBuf::from(SANDBOX_TMP)];
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    let expected_host = Path::new(SANDBOX_TMP).join(&name);
    assert_eq!(
        sandbox.tmp_env(),
        Path::new(&format!("{SANDBOX_TMP}/{name}"))
    );
    assert!(
        expected_host.is_dir(),
        "a writable /tmp should make the per-agent host dir under /tmp: {}",
        expected_host.display()
    );
    assert!(
        !fixture.scratch_tmp.join(&name).exists(),
        "the scratch dir should not receive the per-agent dir when /tmp is bound to itself"
    );
    fs::remove_dir_all(&expected_host).unwrap();
}

#[test]
fn session_tmp_without_a_basename_fails_closed() {
    let fixture = Fixture::new();
    let error = legacy_build(
        &fixture.config,
        &fixture.workspace,
        Path::new("/"),
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("basename"), "{error}");
}

#[test]
fn socket_override_replaces_brokk_sock_without_changing_the_writable_set() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let socket = fixture.session_tmp.join("nested.sock");

    let overridden = sandbox.with_socket_override(&socket).unwrap();
    let argv = overridden.argv("true");
    assert_eq!(
        env_value(&argv, "BROKK_SOCK"),
        Some(socket.to_string_lossy().as_ref())
    );
    assert_eq!(overridden.writable(), sandbox.writable());
    assert_eq!(overridden.posture(), sandbox.posture());
    assert_eq!(overridden.tmp_env(), sandbox.tmp_env());
}

/// Nothing is forwarded by default, so the Brokk bind is the only mount on the
/// `/run` tmpfs.
#[test]
fn mount_view_marks_fixed_and_forwarded_binds_read_only() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.shadow_ssh_config = false;
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    assert!(!sandbox.forwards_keyring());
    let fixed: Vec<Mount> = sandbox
        .mounts()
        .into_iter()
        .filter(|mount| mount.read_only && mount.target.starts_with(SANDBOX_BROKK_EXE))
        .collect();
    assert_eq!(
        fixed,
        vec![Mount {
            source: fixture.brokk_exe.clone(),
            target: SANDBOX_BROKK_EXE.into(),
            read_only: true,
        }]
    );
}

#[test]
fn mount_view_lists_the_forwarded_agent_socket_as_read_only() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.ssh_agent_socket = Some(fixture.session_tmp.join("a"));
    let _agent = unix_listener_at(config.sandbox.ssh_agent_socket.as_ref().unwrap());
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    let forwarded: Vec<Mount> = sandbox
        .mounts()
        .into_iter()
        .filter(|mount| mount.read_only && mount.target == Path::new(SANDBOX_SSH_AGENT))
        .collect();
    assert_eq!(
        forwarded,
        vec![Mount {
            source: config.sandbox.ssh_agent_socket.clone().unwrap(),
            target: SANDBOX_SSH_AGENT.into(),
            read_only: true,
        }]
    );
}

/// The mount view must carry exactly what the argv carries: argv is a
/// projection of it, so structure and strings cannot disagree.
#[test]
fn mounts_project_into_the_argv_binds() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    for mount in sandbox.mounts() {
        let flag = if mount.read_only {
            "--ro-bind"
        } else {
            "--bind"
        };
        let (source, target) = (
            mount.source.to_string_lossy(),
            mount.target.to_string_lossy(),
        );
        assert!(
            window_contains(&argv, &[flag, &source, &target]),
            "mount {mount:?} has no {flag} window in argv: {argv:?}"
        );
    }
}

#[test]
fn mount_list_covers_the_fixed_and_writable_binds_in_order() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);

    assert_eq!(
        sandbox.mounts(),
        vec![
            Mount {
                source: "/".into(),
                target: "/".into(),
                read_only: true
            },
            Mount {
                source: fixture.session_tmp.join(SHADOW_ETC_SSH_DIR),
                target: SANDBOX_SSH_CONFIG_DIR.into(),
                read_only: true,
            },
            Mount {
                source: fixture.session_tmp.join(SHADOW_SSH_DIR).join("config"),
                target: "/home/tester/.ssh/config".into(),
                read_only: true,
            },
            Mount {
                source: fixture
                    .session_tmp
                    .join(SHADOW_SSH_DIR)
                    .join("id_ed25519.pub"),
                target: "/home/tester/.ssh/id_ed25519.pub".into(),
                read_only: true,
            },
            Mount {
                source: fixture.session_tmp.join(SHADOW_SSH_DIR).join("known_hosts"),
                target: "/home/tester/.ssh/known_hosts".into(),
                read_only: true,
            },
            Mount {
                source: fixture.brokk_exe.clone(),
                target: SANDBOX_BROKK_EXE.into(),
                read_only: true
            },
            Mount {
                source: fixture.scratch_tmp.clone(),
                target: PathBuf::from(SANDBOX_TMP),
                read_only: false,
            },
            Mount {
                source: fixture.workspace.clone(),
                target: fixture.workspace.clone(),
                read_only: false
            },
            Mount {
                source: fixture.extras.clone(),
                target: fixture.extras.clone(),
                read_only: false
            },
            Mount {
                source: fixture.session_tmp.join("output"),
                target: fixture.session_tmp.join("output"),
                read_only: true,
            },
            Mount {
                source: fixture.session_tmp.join("attachments"),
                target: fixture.session_tmp.join("attachments"),
                read_only: true,
            },
            Mount {
                source: fixture.session_tmp.join("mcp"),
                target: fixture.session_tmp.join("mcp"),
                read_only: true,
            },
        ]
    );
}

/// Builds a sandbox with each forwarding feature independently on or off. The
/// returned listeners keep the fake host endpoints alive for the assertion.
///
/// Endpoint names stay short: a socket path over the kernel's `sun_path` cap
/// fails to bind. The D-Bus proxy also binds its socket on a tokio task, so a
/// caller that turns keyring forwarding on needs a runtime.
fn sandbox_with_forwarding(
    fixture: &Fixture,
    shadow: bool,
    agent: bool,
    keyring: bool,
) -> (Sandbox, Vec<std::os::unix::net::UnixListener>) {
    let mut config = fixture.config.clone();
    config.sandbox.shadow_ssh_config = shadow;
    let mut host = fixture.host();
    let mut listeners = Vec::new();

    if agent {
        let socket = fixture.session_tmp.join("a");
        listeners.push(unix_listener_at(&socket));
        config.sandbox.ssh_agent_socket = Some(socket);
    }
    // A live host bus is only a reachable Unix socket, so a listener stands in
    // for one; no D-Bus daemon and no network are involved.
    if keyring {
        let bus = fixture._tmp.path().join("b");
        listeners.push(unix_listener_at(&bus));
        config.sandbox.forward_keyring = true;
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(format!("unix:path={}", bus.display())),
        );
    }

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    (sandbox, listeners)
}

/// The keyring proxy is a host endpoint the sandboxed command must not be able
/// to write through, so its bind is read-only and its source is the proxy's own
/// socket under the session temp dir.
#[tokio::test]
async fn mount_view_marks_the_keyring_proxy_read_only() {
    let fixture = Fixture::new();
    let (sandbox, _listeners) = sandbox_with_forwarding(&fixture, true, false, true);

    let keyring: Vec<Mount> = sandbox
        .mounts()
        .into_iter()
        .filter(|mount| mount.target == Path::new(SANDBOX_KEYRING))
        .collect();
    assert_eq!(keyring.len(), 1, "expected exactly one keyring mount");
    assert!(keyring[0].read_only, "keyring proxy bind must be read-only");
    assert!(
        keyring[0].source.starts_with(&fixture.session_tmp),
        "keyring source is not the proxy socket: {:?}",
        keyring[0]
    );
}

/// The `/run` choreography is emitted from mount identity, so every combination
/// of forwarding and shadow settings must still emit exactly: root, the
/// `/etc/ssh` shadow, the tmpfs choreography around the `/run` mounts, then
/// writables -- in that order.
#[tokio::test]
async fn forwarding_combinations_emit_the_run_choreography_in_one_order() {
    for shadow in [true, false] {
        for agent in [true, false] {
            for keyring in [true, false] {
                // Key hiding has its own prefix test; this one pins the
                // forwarding choreography alone.
                let mut fixture = Fixture::new();
                fixture.config.sandbox.hide_ssh_keys = false;
                let (sandbox, _listeners) =
                    sandbox_with_forwarding(&fixture, shadow, agent, keyring);
                let argv = sandbox.argv("true");

                let mut expected: Vec<String> = vec!["--ro-bind".into(), "/".into(), "/".into()];
                if shadow {
                    expected.extend([
                        "--ro-bind".into(),
                        fixture
                            .session_tmp
                            .join(SHADOW_ETC_SSH_DIR)
                            .to_string_lossy()
                            .into_owned(),
                        SANDBOX_SSH_CONFIG_DIR.into(),
                    ]);
                }
                expected.extend([
                    "--tmpfs".into(),
                    "/run".into(),
                    "--dir".into(),
                    RUN_BROKK_DIR.into(),
                    "--dir".into(),
                    SANDBOX_BROKK_BIN_DIR.into(),
                    "--ro-bind".into(),
                    fixture.brokk_exe.to_string_lossy().into_owned(),
                    SANDBOX_BROKK_EXE.into(),
                ]);
                if agent {
                    expected.extend([
                        "--ro-bind".into(),
                        fixture.session_tmp.join("a").to_string_lossy().into_owned(),
                        SANDBOX_SSH_AGENT.into(),
                    ]);
                }
                if keyring {
                    let proxy = fs::read_dir(&fixture.session_tmp)
                        .unwrap()
                        .map(|entry| entry.unwrap().path())
                        .find(|path| {
                            path.file_name()
                                .map(|name| name.to_string_lossy().starts_with("keyring-"))
                                .unwrap_or(false)
                        })
                        .expect("proxy socket");
                    expected.extend([
                        "--ro-bind".into(),
                        proxy.to_string_lossy().into_owned(),
                        SANDBOX_KEYRING.into(),
                    ]);
                }
                expected.extend(["--remount-ro".into(), "/run".into()]);
                expected.extend([
                    "--bind".into(),
                    fixture.scratch_tmp.to_string_lossy().into_owned(),
                    SANDBOX_TMP.into(),
                ]);
                for path in [&fixture.workspace, &fixture.extras] {
                    let path = path.to_string_lossy().into_owned();
                    expected.extend(["--bind".into(), path.clone(), path]);
                }
                let private = fixture.session_tmp.to_string_lossy().into_owned();
                expected.extend(["--tmpfs".into(), private.clone()]);
                for dir in ["output", "attachments", "mcp"] {
                    let path = fixture.session_tmp.join(dir).to_string_lossy().into_owned();
                    expected.extend(["--ro-bind".into(), path.clone(), path]);
                }
                expected.extend(["--remount-ro".into(), private]);
                let prefix: &[String] = &argv[1..1 + expected.len()];
                assert_eq!(
                    prefix,
                    expected.as_slice(),
                    "shadow={shadow} agent={agent} keyring={keyring}: {argv:?}"
                );
            }
        }
    }
}

/// Key hiding adds its own tmpfs and re-binds to the prefix, right after the
/// `/etc/ssh` shadow: the covered directory must exist before anything is bound
/// onto it, and the `/run` choreography must still follow.
#[tokio::test]
async fn key_hiding_emits_its_tmpfs_and_rebinds_right_after_the_etc_shadow() {
    for hide in [true, false] {
        let mut fixture = Fixture::new();
        fixture.config.sandbox.hide_ssh_keys = hide;
        let sandbox = fixture.sandbox(Posture::Bubblewrap);
        let argv = sandbox.argv("true");

        let mut expected: Vec<String> = vec!["--ro-bind".into(), "/".into(), "/".into()];
        expected.extend([
            "--ro-bind".into(),
            fixture
                .session_tmp
                .join(SHADOW_ETC_SSH_DIR)
                .to_string_lossy()
                .into_owned(),
            SANDBOX_SSH_CONFIG_DIR.into(),
        ]);
        if hide {
            expected.extend(["--tmpfs".into(), "/home/tester/.ssh".into()]);
            for file in ["config", "id_ed25519.pub", "known_hosts"] {
                expected.extend([
                    "--ro-bind".into(),
                    fixture
                        .session_tmp
                        .join(SHADOW_SSH_DIR)
                        .join(file)
                        .to_string_lossy()
                        .into_owned(),
                    format!("/home/tester/.ssh/{file}"),
                ]);
            }
        }
        expected.extend(["--tmpfs".into(), "/run".into()]);

        let prefix: &[String] = &argv[1..1 + expected.len()];
        assert_eq!(prefix, expected.as_slice(), "hide={hide}: {argv:?}");
    }
}

/// The whole point of the tmpfs: a private key on the host must not be bound
/// into the sandbox by any window, while the files ssh needs are.
#[test]
fn bubblewrap_binds_only_non_secret_ssh_files_over_the_tmpfs() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");
    let shadow = fixture.session_tmp.join(SHADOW_SSH_DIR);

    assert!(sandbox.hides_ssh_keys());
    assert!(
        window_contains(&argv, &["--tmpfs", "/home/tester/.ssh"]),
        "{argv:?}"
    );
    for name in ["config", "known_hosts", "id_ed25519.pub"] {
        assert!(
            window_contains(
                &argv,
                &[
                    "--ro-bind",
                    shadow.join(name).to_str().unwrap(),
                    &format!("/home/tester/.ssh/{name}")
                ]
            ),
            "{name} was not re-bound over the tmpfs: {argv:?}"
        );
    }
    // The private key is reachable only on the host: neither its host path nor
    // any copy of it may appear in the argv.
    let joined = argv.join("\0");
    assert!(
        !joined.contains(
            &fixture
                .host_ssh_dir
                .join("id_ed25519")
                .to_string_lossy()
                .into_owned()
        ),
        "the host private key path leaked into argv: {argv:?}"
    );
    assert!(
        !shadow.join("id_ed25519").exists(),
        "the private key was copied into the shadow"
    );
}

#[test]
fn hiding_ssh_keys_can_be_disabled() {
    let mut fixture = Fixture::new();
    fixture.config.sandbox.hide_ssh_keys = false;
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert!(!sandbox.hides_ssh_keys());
    assert!(
        !argv.iter().any(|arg| arg.ends_with("/.ssh")),
        "a disabled escape hatch still covers ~/.ssh: {argv:?}"
    );
    assert!(!fixture.session_tmp.join(SHADOW_SSH_DIR).exists());
}

#[test]
fn the_ssh_shadow_carries_the_non_secret_files_only() {
    let fixture = Fixture::new();
    fixture.sandbox(Posture::Bubblewrap);
    let shadow = fixture.session_tmp.join(SHADOW_SSH_DIR);

    for name in ["config", "known_hosts", "id_ed25519.pub"] {
        assert!(
            shadow.join(name).is_file(),
            "{name} is missing from the shadow: {shadow:?}"
        );
    }
    // Only the flat, named set is copied: the private key and the rest of the
    // directory stay out.
    let copied: Vec<String> = fs::read_dir(&shadow)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let mut copied = copied;
    copied.sort();
    assert_eq!(copied, vec!["config", "id_ed25519.pub", "known_hosts"]);
}

#[test]
fn the_ssh_shadow_refuses_symlinked_entries() {
    let fixture = Fixture::new();
    let shadow = fixture.session_tmp.join(SHADOW_SSH_DIR);
    let outside_secret = fixture._tmp.path().join("outside-secret");
    fs::write(&outside_secret, "OUTSIDE SECRET\n").unwrap();

    // Symlinks carrying safe SSH filenames, one pointing at a private key in
    // the same directory and one outside the SSH directory entirely.
    fs::remove_file(fixture.host_ssh_dir.join("config")).unwrap();
    std::os::unix::fs::symlink(
        fixture.host_ssh_dir.join("id_ed25519"),
        fixture.host_ssh_dir.join("config"),
    )
    .unwrap();
    fs::remove_file(fixture.host_ssh_dir.join("known_hosts")).unwrap();
    std::os::unix::fs::symlink(&outside_secret, fixture.host_ssh_dir.join("known_hosts")).unwrap();

    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    for name in ["config", "known_hosts"] {
        assert!(
            !shadow.join(name).exists(),
            "symlinked {name} was copied into the shadow: {shadow:?}"
        );
        assert!(
            fs::symlink_metadata(shadow.join(name)).is_err(),
            "symlinked {name} left an entry in the shadow"
        );
    }
    for entry in fs::read_dir(&shadow).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(
            metadata.file_type().is_file(),
            "non-regular entry in shadow: {path:?}"
        );
        let contents = fs::read(&path).unwrap();
        assert!(
            !contents.windows(b"SECRET".len()).any(|w| w == b"SECRET"),
            "secret material reached the shadow at {path:?}"
        );
    }
    assert!(
        !argv
            .iter()
            .any(|arg| arg == outside_secret.to_str().unwrap()
                || arg == fixture.host_ssh_dir.join("id_ed25519").to_str().unwrap()),
        "a symlink target was bound into the sandbox: {argv:?}"
    );
    assert!(shadow.join("id_ed25519.pub").is_file());
}

#[test]
fn a_missing_ssh_directory_still_gets_an_empty_tmpfs() {
    let fixture = Fixture::new();
    let sandbox = legacy_build_with_etc_ssh(
        &fixture.config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
        &fixture.host_etc_ssh,
        None,
    )
    .unwrap();
    let argv = sandbox.argv("true");

    // Nothing to copy, but the directory is still covered: ssh falls back to
    // built-in defaults and the agent.
    assert!(
        window_contains(&argv, &["--tmpfs", "/home/tester/.ssh"]),
        "{argv:?}"
    );
    assert!(
        !argv.iter().any(|arg| arg.contains(SHADOW_SSH_DIR)),
        "an empty shadow was still bound: {argv:?}"
    );
}

#[test]
fn a_writable_ssh_directory_wins_over_hiding() {
    let fixture = Fixture::new();
    let home = fixture._tmp.path().join("home");
    let ssh = home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths.push(ssh.clone());
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());

    let sandbox = legacy_build_with_etc_ssh(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
        &fixture.host_etc_ssh,
        Some(&ssh),
    )
    .unwrap();

    // A writable bind there would hand the keys back, so hiding steps aside.
    assert!(!sandbox.hides_ssh_keys());
    assert!(
        window_contains(
            &sandbox.argv("true"),
            &["--bind", ssh.to_str().unwrap(), ssh.to_str().unwrap()]
        ),
        "the user's writable ~/.ssh was not bound"
    );
}

#[test]
fn a_relative_host_home_disables_ssh_hiding() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), OsString::from("relative/home"));

    let sandbox = legacy_build_with_etc_ssh(
        &fixture.config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
        &fixture.host_etc_ssh,
        Some(&fixture.host_ssh_dir),
    )
    .unwrap();

    // A relative HOME names no directory a tmpfs can cover.
    assert!(!sandbox.hides_ssh_keys());
    assert!(!sandbox
        .argv("true")
        .iter()
        .any(|arg| arg.ends_with("/.ssh")));
}

#[test]
fn unsafe_posture_never_covers_the_ssh_directory() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Unsafe);
    let argv = sandbox.argv("true");

    assert!(!sandbox.hides_ssh_keys());
    assert!(!argv.iter().any(|arg| arg.ends_with("/.ssh")));
    assert!(!fixture.session_tmp.join(SHADOW_SSH_DIR).exists());
}

#[derive(Clone, Default)]
struct CapturedLog(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CapturedLog {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buffer);
        Ok(buffer.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn capture_warnings<T>(f: impl FnOnce() -> T) -> (T, String) {
    let log = CapturedLog::default();
    let sink = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_writer(move || sink.clone())
        .finish();
    let value = tracing::subscriber::with_default(subscriber, f);
    let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    (value, text)
}

#[test]
fn normal_ssh_hiding_does_not_report_a_bypass_warning() {
    let fixture = Fixture::new();
    let (sandbox, log) = capture_warnings(|| fixture.sandbox(Posture::Bubblewrap));

    assert!(sandbox.hides_ssh_keys());
    assert!(sandbox.ssh_key_hiding_warning().is_none());
    assert!(!log.contains("SSH key hiding"), "{log}");
}

#[test]
fn a_writable_path_covering_ssh_reports_and_logs_the_bypass() {
    let fixture = Fixture::new();
    let home = fixture._tmp.path().join("home");
    let ssh = home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths.push(ssh.clone());
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());

    let (sandbox, log) = capture_warnings(|| {
        legacy_build_with_etc_ssh(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            &fixture.scratch_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
            &fixture.host_etc_ssh,
            Some(&ssh),
        )
        .unwrap()
    });

    assert!(!sandbox.hides_ssh_keys());
    let warning = sandbox
        .ssh_key_hiding_warning()
        .expect("a writable ~/.ssh bypass must be reported");
    assert_eq!(warning, &SshKeyHidingWarning::WritablePath(ssh.clone()));
    assert!(log.contains("SSH key hiding bypassed"), "{log}");
    assert!(log.contains(&ssh.display().to_string()), "{log}");
}

#[test]
fn a_writable_path_inside_ssh_reports_and_logs_the_bypass() {
    let fixture = Fixture::new();
    let home = fixture._tmp.path().join("home");
    let ssh = home.join(".ssh");
    let keys = ssh.join("keys");
    fs::create_dir_all(&keys).unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths.push(keys.clone());
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());

    let (sandbox, log) = capture_warnings(|| {
        legacy_build_with_etc_ssh(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            &fixture.scratch_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
            &fixture.host_etc_ssh,
            Some(&fixture.host_ssh_dir),
        )
        .unwrap()
    });

    // A writable bind inside ~/.ssh would land over the covering tmpfs and
    // re-expose the keys, so hiding must not claim to be active.
    assert!(!sandbox.hides_ssh_keys());
    let warning = sandbox
        .ssh_key_hiding_warning()
        .expect("a writable descendant of ~/.ssh must be reported");
    assert_eq!(warning, &SshKeyHidingWarning::WritablePath(keys.clone()));
    assert!(warning.to_string().contains(&keys.display().to_string()));
    assert!(log.contains("SSH key hiding bypassed"), "{log}");
    assert!(log.contains(&keys.display().to_string()), "{log}");

    let argv = sandbox.argv("true");
    assert!(
        !window_contains(&argv, &["--tmpfs", "/home/tester/.ssh"]),
        "hiding emitted its tmpfs despite the bypass: {argv:?}"
    );
    assert!(
        !argv.iter().any(|arg| arg.contains(SHADOW_SSH_DIR)),
        "hiding bound its shadow despite the bypass: {argv:?}"
    );
    assert!(
        !sandbox
            .describe_paths()
            .contains("private keys are not visible"),
        "the model-facing sandbox description still promises hidden keys: {}",
        sandbox.describe_paths()
    );
}

#[test]
fn a_writable_ancestor_of_ssh_reports_and_logs_the_bypass() {
    let fixture = Fixture::new();
    let home = fixture._tmp.path().join("home");
    let ssh = home.join(".ssh");
    fs::create_dir_all(&ssh).unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths.push(home.clone());
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());

    let (sandbox, log) = capture_warnings(|| {
        legacy_build_with_etc_ssh(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            &fixture.scratch_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
            &fixture.host_etc_ssh,
            Some(&fixture.host_ssh_dir),
        )
        .unwrap()
    });

    assert!(!sandbox.hides_ssh_keys());
    assert_eq!(
        sandbox.ssh_key_hiding_warning(),
        Some(&SshKeyHidingWarning::WritablePath(home.clone()))
    );
    assert!(log.contains("SSH key hiding bypassed"), "{log}");
    assert!(log.contains(&home.display().to_string()), "{log}");
}

#[test]
fn an_unusable_host_home_reports_and_logs_the_bypass() {
    let fixture = Fixture::new();
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), OsString::from("relative/home"));

    let (sandbox, log) = capture_warnings(|| {
        legacy_build_with_etc_ssh(
            &fixture.config,
            &fixture.workspace,
            &fixture.session_tmp,
            &fixture.scratch_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
            &fixture.host_etc_ssh,
            Some(&fixture.host_ssh_dir),
        )
        .unwrap()
    });

    assert!(!sandbox.hides_ssh_keys());
    assert_eq!(
        sandbox.ssh_key_hiding_warning(),
        Some(&SshKeyHidingWarning::UnusableHome)
    );
    assert!(log.contains("SSH key hiding bypassed"), "{log}");
}

#[test]
fn unsafe_posture_and_disabled_hiding_do_not_report_bypass_warnings() {
    let fixture = Fixture::new();
    let (unsafe_sandbox, unsafe_log) = capture_warnings(|| fixture.sandbox(Posture::Unsafe));
    assert!(unsafe_sandbox.ssh_key_hiding_warning().is_none());
    assert!(!unsafe_log.contains("SSH key hiding"), "{unsafe_log}");

    let mut config = fixture.config.clone();
    config.sandbox.hide_ssh_keys = false;
    let (disabled_sandbox, disabled_log) = capture_warnings(|| {
        legacy_build_with_etc_ssh(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            &fixture.scratch_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &fixture.host(),
            &fixture.host_etc_ssh,
            Some(&fixture.host_ssh_dir),
        )
        .unwrap()
    });
    assert!(disabled_sandbox.ssh_key_hiding_warning().is_none());
    assert!(!disabled_log.contains("SSH key hiding"), "{disabled_log}");
}

/// A NUL byte in a host environment value has no argv encoding, so a sandbox
/// carrying one must fail closed at build time instead of emitting a truncated
/// variable. Reachable because only paths, not host env values, are validated
/// at construction.
#[test]
fn a_nul_byte_in_the_host_environment_fails_the_build() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.env_allowlist = vec!["POISONED".to_string()];
    let mut host = fixture.host();
    host.insert(OsString::from("POISONED"), OsString::from("trunc\0ated"));

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap_err();
    assert!(error.to_string().contains("NUL byte"), "{error}");
}

/// The emitter's two `/run`-related groups must stay disjoint, so no mount is
/// emitted twice even when a writable path sits under `/run/brokk`. A writable
/// path there is reachable from config, and the build does not reject it.
#[test]
fn the_run_group_and_the_writable_group_never_overlap() {
    let mounts = vec![
        Mount {
            source: "/".into(),
            target: "/".into(),
            read_only: true,
        },
        Mount {
            source: "/etc/ssh".into(),
            target: SANDBOX_SSH_CONFIG_DIR.into(),
            read_only: true,
        },
        Mount {
            source: "/host/brokk".into(),
            target: SANDBOX_BROKK_EXE.into(),
            read_only: true,
        },
        Mount {
            source: "/host/agent".into(),
            target: SANDBOX_SSH_AGENT.into(),
            read_only: true,
        },
        Mount {
            source: "/run/brokk".into(),
            target: "/run/brokk".into(),
            read_only: false,
        },
        Mount {
            source: "/host/scratch".into(),
            target: SANDBOX_TMP.into(),
            read_only: false,
        },
    ];

    let on_run: Vec<_> = on_run_tmpfs(&mounts).collect();
    let writable: Vec<_> = writable_mounts(&mounts).collect();

    assert_eq!(
        on_run.iter().map(|m| &m.target).collect::<Vec<_>>(),
        vec![Path::new(SANDBOX_BROKK_EXE), Path::new(SANDBOX_SSH_AGENT)],
        "the /run group must keep brokk-exe-then-socket order"
    );
    for mount in &on_run {
        assert!(!writable.contains(mount), "emitted twice: {mount:?}");
    }
    assert_eq!(writable.len(), 2);
}

#[test]
fn socket_override_requires_an_absolute_path() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Unsafe);
    assert!(sandbox
        .with_socket_override(Path::new("relative.sock"))
        .is_err());
}

#[test]
fn brokk_executable_is_bound_at_the_fixed_path() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert!(window_contains(&argv, &["--tmpfs", "/run"]));
    assert!(window_contains(&argv, &["--dir", "/run/brokk"]));
    assert!(window_contains(&argv, &["--dir", "/run/brokk/bin"]));
    assert!(window_contains(
        &argv,
        &[
            "--ro-bind",
            &fixture.brokk_exe.to_string_lossy(),
            SANDBOX_BROKK_EXE,
        ]
    ));
    assert!(window_contains(&argv, &["--remount-ro", "/run"]));
}

#[test]
fn env_is_cleared_and_only_the_allowlist_reaches_the_sandbox() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    let clear_index = argv.iter().position(|arg| arg == "--clearenv").unwrap();
    let setenv_index = argv.iter().position(|arg| arg == "--setenv").unwrap();
    assert!(
        clear_index < setenv_index,
        "--clearenv must precede --setenv"
    );

    let expected_path = format!("{SANDBOX_BROKK_BIN_DIR}:{}", fixture.bin.display());
    assert_eq!(env_value(&argv, "PATH"), Some(expected_path.as_str()));
    assert_eq!(env_value(&argv, "HOME"), Some("/home/tester"));
    assert_eq!(env_value(&argv, "USER"), Some("tester"));
    assert_eq!(env_value(&argv, "LANG"), Some("C.UTF-8"));
    assert_eq!(env_value(&argv, "BROKK_SOCK"), Some("/run/brokk.sock"));
    assert_eq!(env_value(&argv, "ALLOWED_ENV"), Some("allowed-value"));
    assert_eq!(env_value(&argv, "ABSENT_ENV"), None);

    let joined = argv.join("\0");
    assert!(
        !joined.contains("sk-secret-never-in-sandbox"),
        "provider key leaked into sandbox argv: {argv:?}"
    );
    assert!(
        !joined.contains("OPENAI_API_KEY"),
        "non-allowlisted key name leaked into sandbox argv: {argv:?}"
    );
}

/// The temp variables must name the per-agent short in-sandbox path, never the
/// UUID-named host session dir: tools with `sun_path` and path-length limits
/// fail on the latter.
#[test]
fn temp_variables_point_at_the_per_agent_sandbox_tmp() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    let name = fixture
        .session_tmp
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let expected = format!("{SANDBOX_TMP}/{name}");
    for var in TEMP_ENV {
        assert_eq!(
            env_value(&argv, var),
            Some(expected.as_str()),
            "{var} must point at {expected}"
        );
    }
    assert_eq!(sandbox.tmp_env(), Path::new(&expected));
    assert!(
        fixture.scratch_tmp.join(&name).is_dir(),
        "the per-agent host temp directory was not created under scratch: {expected}"
    );
    let session_tmp = fixture.session_tmp.to_string_lossy().into_owned();
    assert!(
        !argv.windows(3).any(|window| window[0] == "--setenv"
            && TEMP_ENV.contains(&window[1].as_str())
            && window[2] == session_tmp),
        "the host session temp path leaked into a temp variable: {argv:?}"
    );
}

#[test]
fn xdg_state_variables_point_into_the_short_sandbox_tmp() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    for (name, subdir, _) in XDG_ENV {
        let expected = format!("{SANDBOX_XDG_ROOT}/{subdir}");
        assert_eq!(
            env_value(&argv, name),
            Some(expected.as_str()),
            "{name} must point into the sandbox scratch"
        );
        assert!(
            fixture
                .scratch_tmp
                .join(HOST_XDG_ROOT)
                .join(subdir)
                .is_dir(),
            "the host scratch dir for {name} was not created"
        );
    }
}

#[test]
fn allowlisted_host_xdg_values_cannot_override_scratch_redirects() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config
        .sandbox
        .env_allowlist
        .push("XDG_CACHE_HOME".to_string());
    let mut host = fixture.host();
    host.insert(
        OsString::from("XDG_CACHE_HOME"),
        OsString::from("/home/tester/.cache"),
    );
    let sandbox = legacy_build_with_etc_ssh(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
        &fixture.host_etc_ssh,
        Some(fixture.host_ssh_dir.as_path()),
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "XDG_CACHE_HOME"),
        Some(format!("{SANDBOX_XDG_ROOT}/cache").as_str())
    );
}

#[test]
fn writable_home_xdg_dir_is_honored_instead_of_redirected() {
    let fixture = Fixture::new();
    let home = fixture._tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let cache = home.join(".cache");
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths.push(cache.clone());
    let mut host = fixture.host();
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());
    let sandbox = legacy_build_with_etc_ssh(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
        &fixture.host_etc_ssh,
        Some(fixture.host_ssh_dir.as_path()),
    )
    .unwrap();
    let argv = sandbox.argv("true");

    // Unset host XDG_CACHE_HOME stays unset so tools fall back to the now
    // writable `~/.cache`; the other XDG dirs are still redirected.
    assert_eq!(env_value(&argv, "XDG_CACHE_HOME"), None);
    assert_eq!(
        env_value(&argv, "XDG_DATA_HOME"),
        Some(format!("{SANDBOX_XDG_ROOT}/data").as_str())
    );
    assert_eq!(
        env_value(&argv, "XDG_STATE_HOME"),
        Some(format!("{SANDBOX_XDG_ROOT}/state").as_str())
    );
}

#[test]
fn explicit_host_xdg_value_under_a_writable_path_is_forwarded() {
    let fixture = Fixture::new();
    let custom = fixture._tmp.path().join("custom-cache");
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths.push(custom.clone());
    let mut host = fixture.host();
    host.insert(
        OsString::from("XDG_CACHE_HOME"),
        custom.as_os_str().to_os_string(),
    );
    let sandbox = legacy_build_with_etc_ssh(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
        &fixture.host_etc_ssh,
        Some(fixture.host_ssh_dir.as_path()),
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "XDG_CACHE_HOME"),
        Some(custom.to_str().unwrap())
    );
}

#[test]
fn unsafe_posture_does_not_redirect_xdg() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Unsafe);

    for (name, _, _) in XDG_ENV {
        let key = OsStr::new(name);
        assert!(
            !sandbox.env.iter().any(|(name, _)| name == key),
            "unsafe posture must not force {name}"
        );
    }
    assert!(!fixture.scratch_tmp.join(HOST_XDG_ROOT).exists());
}

#[test]
fn empty_allowlist_name_and_missing_host_vars_add_nothing() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.env_allowlist = vec!["".to_string(), "ABSENT_ENV".to_string()];
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert_eq!(env_value(&argv, ""), None);
    assert_eq!(env_value(&argv, "ABSENT_ENV"), None);
}

#[test]
fn unsafe_posture_runs_plain_bash_in_the_workspace_and_redirects_temp() {
    let fixture = Fixture::new();
    let name = format!("brokk-test-unsafe-{}", uuid::Uuid::now_v7());
    let session_tmp = fixture._tmp.path().join(&name);
    let sandbox = legacy_build(
        &fixture.config,
        &fixture.workspace,
        &session_tmp,
        &fixture.scratch_tmp,
        Posture::Unsafe,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();
    let host_tmp = Path::new(SANDBOX_TMP).join(&name);
    assert!(
        host_tmp.is_dir(),
        "unsafe per-agent host temp directory was not created: {}",
        host_tmp.display()
    );

    assert_eq!(sandbox.posture(), Posture::Unsafe);
    assert_eq!(
        sandbox.argv("echo hi"),
        vec![
            fixture.bin.join("bash").to_string_lossy().into_owned(),
            "-lc".to_string(),
            "echo hi".to_string(),
        ]
    );

    let expected = format!("{SANDBOX_TMP}/{name}");
    assert_eq!(sandbox.tmp_env(), Path::new(&expected));
    let command = sandbox.command("echo hi");
    let std_command = command.as_std();
    assert_eq!(
        std_command.get_current_dir(),
        Some(fixture.workspace.as_path())
    );
    let env: HashMap<_, _> = std_command.get_envs().collect();
    for var in TEMP_ENV {
        assert_eq!(
            env.get(OsStr::new(var)).and_then(|value| *value),
            Some(OsStr::new(&expected)),
            "{var} must point at {expected} in unsafe mode"
        );
    }
    fs::remove_dir_all(&host_tmp).unwrap();
}

#[test]
fn fail_closed_when_bwrap_is_missing() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.bin.join("bwrap")).unwrap();

    let error = legacy_build(
        &fixture.config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    assert!(error.to_string().contains("bwrap"), "{error}");
}

#[test]
fn unsafe_posture_does_not_require_bwrap() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.bin.join("bwrap")).unwrap();

    let sandbox = legacy_build(
        &fixture.config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Unsafe,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    assert_eq!(sandbox.posture(), Posture::Unsafe);
}

#[test]
fn socket_override_retains_ssh_agent_forwarding() {
    let fixture = Fixture::new();
    let host_sock = fixture._tmp.path().join("agent.sock");
    let listener = unix_listener_at(&host_sock);

    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        host_sock.as_os_str().to_os_string(),
    );
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    assert!(sandbox.forwards_ssh_agent());

    let overridden = sandbox
        .with_socket_override(&fixture.session_tmp.join("sub.sock"))
        .unwrap();
    let argv = overridden.argv("true");

    assert_eq!(env_value(&argv, "SSH_AUTH_SOCK"), Some(SANDBOX_SSH_AGENT));
    assert!(
        window_contains(
            &argv,
            &["--ro-bind", &host_sock.to_string_lossy(), SANDBOX_SSH_AGENT]
        ),
        "socket override lost the ssh bind: {argv:?}"
    );
    assert_eq!(
        env_value(&argv, "BROKK_SOCK"),
        Some(
            fixture
                .session_tmp
                .join("sub.sock")
                .to_string_lossy()
                .as_ref()
        )
    );
    drop(listener);
}

#[test]
fn unsafe_posture_ignores_forwarding_and_inherits_the_host_agent() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    // No SSH_AUTH_SOCK on the host: unsafe must not fail on it.
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Unsafe,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    assert!(!sandbox.forwards_ssh_agent());
    let command = sandbox.command("env");
    // Unsafe inherits the host environment; nothing is forced.
    let env: HashMap<_, _> = command.as_std().get_envs().collect();
    assert_eq!(
        env.get(OsStr::new("SSH_AUTH_SOCK"))
            .and_then(|value| *value),
        None
    );
    let std_command = command.as_std();
    assert_eq!(
        std_command.get_current_dir(),
        Some(fixture.workspace.as_path())
    );
}

#[test]
fn non_absolute_extras_are_rejected() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths = vec![PathBuf::from("relative/extra")];

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    assert!(error.to_string().contains("absolute"), "{error}");
}

#[test]
fn missing_extras_are_created_so_they_can_be_bound() {
    let fixture = Fixture::new();
    let extra = fixture._tmp.path().join("not-yet-there");
    let mut config = fixture.config.clone();
    config.sandbox.extra_writable_paths = vec![extra.clone()];

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    assert!(extra.is_dir());
    assert!(sandbox.writable().extras.contains(&extra));
}

#[test]
fn boot_check_finds_all_tools_on_a_fake_path() {
    let fixture = Fixture::new();
    for tool in REQUIRED_HOST_TOOLS {
        fake_executable(&fixture.bin.join(tool));
    }
    let sandbox = fixture.sandbox(Posture::Bubblewrap);

    let report = sandbox.boot_check().unwrap();

    for tool in REQUIRED_HOST_TOOLS {
        assert!(report.found.contains(&tool.to_string()), "missing {tool}");
    }
    assert!(report.found.contains(&"brokk".to_string()));
    assert!(report.missing.is_empty());
}

#[test]
fn boot_check_reports_missing_tools() {
    let fixture = Fixture::new();
    for tool in REQUIRED_HOST_TOOLS {
        if *tool != "lynx" && *tool != "yq" {
            fake_executable(&fixture.bin.join(tool));
        }
    }
    let sandbox = fixture.sandbox(Posture::Bubblewrap);

    let error = sandbox.boot_check().unwrap_err();
    let message = error.to_string();

    assert!(message.contains("lynx"), "{message}");
    assert!(message.contains("yq"), "{message}");
    assert!(!message.contains("bwrap"), "{message}");
}

#[test]
fn boot_check_reports_a_missing_brokk_executable() {
    let fixture = Fixture::new();
    for tool in REQUIRED_HOST_TOOLS {
        fake_executable(&fixture.bin.join(tool));
    }
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    fs::remove_file(&fixture.brokk_exe).unwrap();

    let error = sandbox.boot_check().unwrap_err();

    assert!(error.to_string().contains("brokk"), "{error}");
}

fn unix_listener_at(path: &Path) -> std::os::unix::net::UnixListener {
    std::os::unix::net::UnixListener::bind(path).unwrap()
}

#[test]
fn ssh_forwarding_without_a_host_agent_fails_actionably() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    // fixture.host() carries no SSH_AUTH_SOCK.
    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("SSH_AUTH_SOCK"), "{message}");
    assert!(message.contains("forward_ssh_agent"), "{message}");
}

#[test]
fn ssh_forwarding_rejects_a_relative_host_socket() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        OsString::from("relative/agent.sock"),
    );

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap_err();

    assert!(error.to_string().contains("absolute"), "{error}");
}

#[test]
fn ssh_forwarding_rejects_a_missing_socket() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    let missing = fixture._tmp.path().join("gone.sock");
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        missing.as_os_str().to_os_string(),
    );

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("does not exist"), "{message}");
}

#[test]
fn ssh_forwarding_rejects_a_non_socket_file() {
    let fixture = Fixture::new();
    let plain = fixture._tmp.path().join("plain.txt");
    fs::write(&plain, b"not an agent").unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        plain.as_os_str().to_os_string(),
    );

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap_err();

    assert!(error.to_string().contains("not a Unix socket"), "{error}");
}

#[test]
fn ssh_forwarding_prevents_an_allowlisted_host_sock_from_leaking() {
    let fixture = Fixture::new();
    let host_sock = fixture._tmp.path().join("agent.sock");
    let listener = unix_listener_at(&host_sock);

    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    config
        .sandbox
        .env_allowlist
        .push("SSH_AUTH_SOCK".to_string());
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        host_sock.as_os_str().to_os_string(),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "SSH_AUTH_SOCK"),
        Some(SANDBOX_SSH_AGENT),
        "the allowlisted host path must not override the forwarded fixed path"
    );
    // The host socket path may appear only as the ro-bind source, never
    // as a value; exactly one occurrence in the whole argv.
    let host_str = host_sock.to_string_lossy().into_owned();
    assert_eq!(
        argv.iter().filter(|arg| *arg == &host_str).count(),
        1,
        "host socket path leaked into an env value: {argv:?}"
    );
    drop(listener);
}

#[test]
fn ssh_forwarding_off_by_default_adds_no_mount_and_no_ssh_auth_sock() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert_eq!(env_value(&argv, "SSH_AUTH_SOCK"), None);
    assert!(
        !argv.iter().any(|arg| arg == SANDBOX_SSH_AGENT),
        "default-off run still mentions the ssh agent path: {argv:?}"
    );
    assert!(
        !argv.iter().any(|arg| arg.contains("ssh_agent")),
        "default-off run still mentions a ssh agent mount: {argv:?}"
    );
}

#[test]
fn ssh_forwarding_opt_in_binds_the_host_socket_at_the_fixed_path() {
    let fixture = Fixture::new();
    let host_sock = fixture._tmp.path().join("agent.sock");
    let listener = unix_listener_at(&host_sock);

    let mut config = fixture.config.clone();
    config.sandbox.forward_ssh_agent = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        host_sock.as_os_str().to_os_string(),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let argv = sandbox.argv("true");

    // The fixed sandbox path, independent of where the host socket lives.
    assert_eq!(
        env_value(&argv, "SSH_AUTH_SOCK"),
        Some(SANDBOX_SSH_AGENT),
        "{argv:?}"
    );
    assert!(
        window_contains(
            &argv,
            &["--ro-bind", &host_sock.to_string_lossy(), SANDBOX_SSH_AGENT]
        ),
        "host socket is not ro-bound at the fixed path: {argv:?}"
    );
    // The host socket path must not itself appear as an env value.
    assert_eq!(
        env_value(&argv, "SSH_AUTH_SOCK").unwrap(),
        SANDBOX_SSH_AGENT
    );
    drop(listener);
}

#[test]
fn ssh_agent_socket_selects_an_explicit_agent_socket() {
    let fixture = Fixture::new();
    let explicit = fixture.workspace.join("d.sock");
    let listener = unix_listener_at(&explicit);
    // No SSH_AUTH_SOCK on the host: the explicit socket alone opts in.
    let mut config = fixture.config.clone();
    config.sandbox.ssh_agent_socket = Some(explicit.clone());

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();
    assert!(sandbox.forwards_ssh_agent());
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "SSH_AUTH_SOCK"),
        Some(SANDBOX_SSH_AGENT),
        "{argv:?}"
    );
    assert!(
        window_contains(
            &argv,
            &["--ro-bind", &explicit.to_string_lossy(), SANDBOX_SSH_AGENT]
        ),
        "explicit socket is not ro-bound at the fixed path: {argv:?}"
    );
    drop(listener);
}

#[test]
fn ssh_agent_socket_rejects_a_missing_path_naming_the_setting() {
    let fixture = Fixture::new();
    let missing = fixture.workspace.join("gone.sock");
    let mut config = fixture.config.clone();
    config.sandbox.ssh_agent_socket = Some(missing);

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("sandbox.ssh_agent_socket"),
        "error must name the setting: {message}"
    );
    assert!(
        message.contains("does not exist"),
        "error must explain the problem: {message}"
    );
}

#[test]
fn ssh_agent_socket_rejects_a_non_socket_path_naming_the_setting() {
    let fixture = Fixture::new();
    let plain = fixture.workspace.join("plain.txt");
    fs::write(&plain, b"not an agent").unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.ssh_agent_socket = Some(plain);

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("sandbox.ssh_agent_socket"),
        "error must name the setting: {message}"
    );
    assert!(
        message.contains("not a Unix socket"),
        "error must explain the problem: {message}"
    );
}

#[test]
fn ssh_agent_socket_rejects_a_relative_path_naming_the_setting() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.ssh_agent_socket = Some(PathBuf::from("relative/agent.sock"));

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(
        message.contains("sandbox.ssh_agent_socket"),
        "error must name the setting: {message}"
    );
    assert!(
        message.contains("absolute"),
        "error must explain the problem: {message}"
    );
}

#[test]
fn ssh_agent_socket_takes_precedence_over_the_host_env() {
    let fixture = Fixture::new();
    let explicit = fixture.workspace.join("e.sock");
    let listener = unix_listener_at(&explicit);
    // A perfectly healthy host agent exists — it must lose to the explicit
    // socket without being consulted.
    let host_sock = fixture._tmp.path().join("agent.sock");
    let host_listener = unix_listener_at(&host_sock);

    let mut config = fixture.config.clone();
    config.sandbox.ssh_agent_socket = Some(explicit.clone());
    let mut host = fixture.host();
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        host_sock.as_os_str().to_os_string(),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "SSH_AUTH_SOCK"),
        Some(SANDBOX_SSH_AGENT),
        "{argv:?}"
    );
    assert!(
        window_contains(
            &argv,
            &["--ro-bind", &explicit.to_string_lossy(), SANDBOX_SSH_AGENT]
        ),
        "the explicit socket must be the bound source: {argv:?}"
    );
    // The host agent path is never the mount source and never leaks.
    assert!(
        !argv.iter().any(|arg| *arg == *host_sock.to_string_lossy()),
        "the host SSH_AUTH_SOCK path leaked into argv: {argv:?}"
    );
    drop(listener);
    drop(host_listener);
}

#[tokio::test]
async fn keyring_forwarding_off_by_default_adds_no_mount_env_or_proxy() {
    let fixture = Fixture::new();
    let sandbox = fixture.sandbox(Posture::Bubblewrap);
    let argv = sandbox.argv("true");

    assert!(!sandbox.forwards_keyring());
    assert_eq!(env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"), None);
    assert!(
        !argv.iter().any(|arg| arg == SANDBOX_KEYRING),
        "default-off run still mentions the keyring path: {argv:?}"
    );
    assert!(
        !argv
            .iter()
            .any(|arg| arg.contains("dbus") || arg.contains("keyring")),
        "default-off run still mentions a keyring proxy: {argv:?}"
    );
    let entries: Vec<_> = fs::read_dir(&fixture.session_tmp)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    // The SSH shadows and sandbox artifact roots are the intentional session
    // artifacts; no forwarding feature may leave anything else behind.
    assert!(
        entries.iter().all(|name| {
            name == SHADOW_ETC_SSH_DIR
                || name == SHADOW_SSH_DIR
                || name == "output"
                || name == "attachments"
                || name == "mcp"
        }),
        "default-off created session files: {entries:?}"
    );
}

#[tokio::test]
async fn keyring_forwarding_opt_in_binds_the_proxy_at_the_fixed_path_and_forces_env() {
    let fixture = Fixture::new();
    let host_bus = fixture._tmp.path().join("session-bus");
    let _host_listener = unix_listener_at(&host_bus);
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("DBUS_SESSION_BUS_ADDRESS"),
        OsString::from(format!("unix:path={}", host_bus.display())),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    assert!(sandbox.forwards_keyring());
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
        Some(format!("unix:path={SANDBOX_KEYRING}").as_str()),
        "{argv:?}"
    );
    let mount_index = argv
        .windows(3)
        .position(|window| {
            window[0] == "--ro-bind"
                && window[2] == SANDBOX_KEYRING
                && Path::new(&window[1]).starts_with(&fixture.session_tmp)
        })
        .unwrap_or_else(|| panic!("missing fixed keyring proxy mount: {argv:?}"));
    let remount_index = argv
        .windows(2)
        .position(|window| window == ["--remount-ro", "/run"])
        .expect("remount-ro /run");
    assert!(
        mount_index < remount_index,
        "keyring mount must precede --remount-ro /run: {argv:?}"
    );
    let proxy_socket = PathBuf::from(&argv[mount_index + 1]);
    assert!(
        proxy_socket.exists(),
        "proxy socket not created: {proxy_socket:?}"
    );

    drop(sandbox);
    assert!(
        !proxy_socket.exists(),
        "proxy socket survived its last sandbox holder: {proxy_socket:?}"
    );
}

#[tokio::test]
async fn explicit_keyring_bus_address_wins_and_never_falls_back_to_host_env() {
    let fixture = Fixture::new();
    let explicit_bus = fixture._tmp.path().join("explicit-bus");
    let _explicit_listener = unix_listener_at(&explicit_bus);
    let host_bus = fixture._tmp.path().join("host-bus");
    let _host_listener = unix_listener_at(&host_bus);
    // The host env points at a different live bus: it must be ignored.
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", explicit_bus.display()));
    let mut host = fixture.host();
    host.insert(
        OsString::from("DBUS_SESSION_BUS_ADDRESS"),
        OsString::from(format!("unix:path={}", host_bus.display())),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let argv = sandbox.argv("true");
    assert!(sandbox.forwards_keyring());
    assert_eq!(
        env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
        Some(format!("unix:path={SANDBOX_KEYRING}").as_str())
    );
    let host_path = host_bus.to_string_lossy().into_owned();
    assert!(
        !argv.contains(&host_path),
        "host bus path leaked despite explicit override: {argv:?}"
    );

    // An unusable explicit address errors naming the setting and does not
    // silently use the healthy host bus.
    config.sandbox.keyring_bus_address = Some("tcp:host=127.0.0.1,port=1234".to_string());
    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("sandbox.keyring_bus_address"),
        "error must name the override setting: {message}"
    );
    assert!(
        message.to_ascii_lowercase().contains("unsupported"),
        "error should explain the unsupported address: {message}"
    );
}

#[test]
fn keyring_forwarding_without_a_usable_host_bus_fails_actionably() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("sandbox.forward_keyring"), "{message}");
    assert!(message.contains("DBUS_SESSION_BUS_ADDRESS"), "{message}");
    assert!(message.contains("sandbox.keyring_bus_address"), "{message}");

    let plain = fixture._tmp.path().join("plain.txt");
    fs::write(&plain, b"not a socket").unwrap();
    let missing = fixture._tmp.path().join("missing-bus");
    for (address, needle) in [
        ("tcp:host=127.0.0.1,port=1234".to_string(), "unsupported"),
        ("unix:abstract=/tmp/bus".to_string(), "abstract"),
        ("unix:path=%ZZ".to_string(), "percent"),
        (format!("unix:path={}", missing.display()), "does not exist"),
        (
            format!("unix:path={}", plain.display()),
            "not a Unix socket",
        ),
    ] {
        let mut host = fixture.host();
        host.insert(
            OsString::from("DBUS_SESSION_BUS_ADDRESS"),
            OsString::from(address),
        );
        let error = legacy_build(
            &config,
            &fixture.workspace,
            &fixture.session_tmp,
            &fixture.scratch_tmp,
            Posture::Bubblewrap,
            &fixture.brokk_exe,
            &host,
        )
        .unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("sandbox.forward_keyring"),
            "error must name the config key: {message}"
        );
        assert!(
            message.contains(needle),
            "error should mention {needle:?}: {message}"
        );
    }
}

#[test]
fn keyring_forwarding_toggle_off_ignores_explicit_bus_address() {
    let fixture = Fixture::new();
    let explicit_bus = fixture._tmp.path().join("explicit-bus");
    let _explicit_listener = unix_listener_at(&explicit_bus);
    let mut config = fixture.config.clone();
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", explicit_bus.display()));

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert!(!sandbox.forwards_keyring());
    assert_eq!(env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"), None);
    assert!(!argv.iter().any(|arg| arg == SANDBOX_KEYRING));
    // The SSH shadows and artifact roots are the default-on session artifacts.
    assert!(fs::read_dir(&fixture.session_tmp)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .all(|name| {
            name == SHADOW_ETC_SSH_DIR
                || name == SHADOW_SSH_DIR
                || name == "output"
                || name == "attachments"
                || name == "mcp"
        }));

    // Even an invalid explicit address is inert while the toggle is off.
    let mut config = fixture.config.clone();
    config.sandbox.keyring_bus_address = Some("not even an address".to_string());
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();
    assert!(!sandbox.forwards_keyring());
}

#[test]
fn keyring_forwarding_rejects_a_stale_bus_socket_naming_the_config_key() {
    let fixture = Fixture::new();
    let stale = fixture._tmp.path().join("stale-bus");
    {
        let listener = unix_listener_at(&stale);
        drop(listener);
    }
    assert!(
        stale.exists(),
        "stale socket file should remain after listener drop"
    );
    let stale_path = stale.to_string_lossy().into_owned();
    let stale_address = format!("unix:path={stale_path}");

    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(stale_address.clone());
    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("sandbox.keyring_bus_address"),
        "stale override error must name the setting: {message}"
    );
    assert!(
        message.to_ascii_lowercase().contains("not reachable")
            || message.to_ascii_lowercase().contains("connection"),
        "stale override error should explain unreachability: {message}"
    );
    assert!(
        !message.contains(&stale_address),
        "stale override error must not leak the raw address: {message}"
    );

    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("DBUS_SESSION_BUS_ADDRESS"),
        OsString::from(stale_address.clone()),
    );
    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("sandbox.forward_keyring"),
        "stale host bus error must name the config key: {message}"
    );
    assert!(
        !message.contains(&stale_address),
        "stale host bus error must not leak the raw address: {message}"
    );
}

#[test]
fn keyring_bus_address_rejects_a_non_socket_naming_the_setting() {
    let fixture = Fixture::new();
    let plain = fixture._tmp.path().join("plain-bus");
    fs::write(&plain, b"not a socket").unwrap();
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some(format!("unix:path={}", plain.display()));

    let error = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap_err();

    let message = error.to_string();
    assert!(message.contains("sandbox.keyring_bus_address"), "{message}");
    assert!(message.contains("not a Unix socket"), "{message}");
}

#[tokio::test]
async fn keyring_forwarding_prevents_an_allowlisted_host_bus_from_leaking() {
    let fixture = Fixture::new();
    let host_bus = fixture._tmp.path().join("session-bus");
    let _host_listener = unix_listener_at(&host_bus);
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    config
        .sandbox
        .env_allowlist
        .push("DBUS_SESSION_BUS_ADDRESS".to_string());
    let mut host = fixture.host();
    host.insert(
        OsString::from("DBUS_SESSION_BUS_ADDRESS"),
        OsString::from(format!("unix:path={}", host_bus.display())),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert_eq!(
        env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
        Some(format!("unix:path={SANDBOX_KEYRING}").as_str()),
        "the allowlisted host bus must not override the forced proxy path"
    );
    let host_path = host_bus.to_string_lossy().into_owned();
    assert!(
        !argv.contains(&host_path),
        "host bus path leaked into argv: {argv:?}"
    );
}

#[test]
fn keyring_forwarding_off_still_honors_allowlist_unchanged() {
    let fixture = Fixture::new();
    let host_bus = fixture._tmp.path().join("session-bus");
    let _host_listener = unix_listener_at(&host_bus);
    let mut config = fixture.config.clone();
    config
        .sandbox
        .env_allowlist
        .push("DBUS_SESSION_BUS_ADDRESS".to_string());
    let mut host = fixture.host();
    let host_address = format!("unix:path={}", host_bus.display());
    host.insert(
        OsString::from("DBUS_SESSION_BUS_ADDRESS"),
        OsString::from(&host_address),
    );

    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let argv = sandbox.argv("true");

    assert!(!sandbox.forwards_keyring());
    assert_eq!(
        env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
        Some(host_address.as_str()),
        "off forwarding must leave allowlist behavior unchanged"
    );
    assert!(!argv.iter().any(|arg| arg == SANDBOX_KEYRING));
}

#[tokio::test]
async fn socket_override_retains_keyring_proxy_and_mount() {
    let fixture = Fixture::new();
    let host_bus = fixture._tmp.path().join("session-bus");
    let _host_listener = unix_listener_at(&host_bus);
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    let mut host = fixture.host();
    host.insert(
        OsString::from("DBUS_SESSION_BUS_ADDRESS"),
        OsString::from(format!("unix:path={}", host_bus.display())),
    );
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Bubblewrap,
        &fixture.brokk_exe,
        &host,
    )
    .unwrap();
    let proxy_socket = sandbox
        .argv("true")
        .windows(3)
        .find(|window| {
            window[0] == "--ro-bind"
                && window[2] == SANDBOX_KEYRING
                && Path::new(&window[1]).starts_with(&fixture.session_tmp)
        })
        .map(|window| PathBuf::from(&window[1]))
        .expect("keyring proxy mount");

    let overridden = sandbox
        .with_socket_override(&fixture.session_tmp.join("sub.sock"))
        .unwrap();
    let argv = overridden.argv("true");
    assert!(overridden.forwards_keyring());
    assert_eq!(
        env_value(&argv, "DBUS_SESSION_BUS_ADDRESS"),
        Some(format!("unix:path={SANDBOX_KEYRING}").as_str())
    );
    assert!(window_contains(
        &argv,
        &[
            "--ro-bind",
            proxy_socket.to_string_lossy().as_ref(),
            SANDBOX_KEYRING,
        ]
    ));

    drop(sandbox);
    assert!(
        proxy_socket.exists(),
        "override must keep the proxy alive after the original drops"
    );
    drop(overridden);
    assert!(
        !proxy_socket.exists(),
        "last holder drop must remove socket"
    );
}

#[test]
fn unsafe_posture_ignores_keyring_forwarding() {
    let fixture = Fixture::new();
    let mut config = fixture.config.clone();
    config.sandbox.forward_keyring = true;
    config.sandbox.keyring_bus_address = Some("not even an address".to_string());
    let sandbox = legacy_build(
        &config,
        &fixture.workspace,
        &fixture.session_tmp,
        &fixture.scratch_tmp,
        Posture::Unsafe,
        &fixture.brokk_exe,
        &fixture.host(),
    )
    .unwrap();

    assert!(!sandbox.forwards_keyring());
    let argv = sandbox.argv("true");
    assert!(!argv.iter().any(|arg| arg == SANDBOX_KEYRING));
}

fn userns_unavailable(stderr: &str) -> bool {
    let stderr = stderr.to_ascii_lowercase();
    stderr.contains("namespace")
        || stderr.contains("permission denied")
        || stderr.contains("operation not permitted")
}

#[tokio::test]
async fn real_bwrap_confines_writes_and_allows_stdout() {
    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let session_tmp = tmp.path().join("session");
    let scratch = tmp.path().join("scratch");
    let extras = tmp.path().join("extras");
    let outside = tmp.path().join("outside.txt");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&session_tmp).unwrap();

    let config = Config {
        sandbox: SandboxConfig {
            extra_writable_paths: vec![extras.clone()],
            env_allowlist: Vec::new(),
            ..Default::default()
        },
        ..Default::default()
    };
    let brokk_exe = std::env::current_exe().unwrap();
    let layout = crate::session::SessionLayout::new(&session_tmp).with_scratch(&scratch);
    let sandbox = Sandbox::with_brokk_exe(
        &config,
        &workspace,
        &layout,
        Posture::Bubblewrap,
        &brokk_exe,
    )
    .unwrap();

    let outside_quoted = outside.to_string_lossy().replace('\'', "'\\''");
    let extras_quoted = extras.to_string_lossy().replace('\'', "'\\''");
    let script = format!(
        "echo stdout-works\n\
             test -x '{SANDBOX_BROKK_EXE}' && command -v brokk && echo brokk-reachable\n\
             echo inside > inside.txt\n\
             echo extra > '{extras_quoted}/extra.txt'\n\
             echo short > {SANDBOX_TMP}/sandbox-tmp.txt && echo tmp-write-works\n\
             if echo nope > '{outside_quoted}' 2>/dev/null; then\n\
               echo outside-write-allowed; exit 7;\n\
             else\n\
               echo outside-write-denied;\n\
             fi\n\
             if echo nope > /run/brokk/evil 2>/dev/null; then\n\
               echo run-write-allowed; exit 8;\n\
             else\n\
               echo run-write-denied;\n\
             fi"
    );

    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(&script).output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
        Err(_) => panic!("bwrap smoke test timed out"),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!(
            "skipping real bwrap smoke test: user namespaces unavailable on this host: {stderr}"
        );
        return;
    }

    assert!(
        output.status.success(),
        "bwrap smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(stdout.contains("stdout-works"), "stdout missing: {stdout}");
    assert!(
        stdout.contains("brokk-reachable"),
        "brokk executable not reachable: {stdout}"
    );
    assert!(
        stdout.contains("outside-write-denied"),
        "outside write was not denied: {stdout}"
    );
    assert!(
        stdout.contains("run-write-denied"),
        "the /run brokk tmpfs was writable: {stdout}"
    );
    assert!(workspace.join("inside.txt").is_file());
    assert!(extras.join("extra.txt").is_file());
    assert!(!outside.exists(), "outside path was writable: {outside:?}");
    assert!(
        fs::read_to_string(scratch.join("sandbox-tmp.txt"))
            .unwrap()
            .trim()
            == "short",
        "the sandbox's /tmp is not the host scratch dir: {stdout}"
    );
}

/// End-to-end proof that a command hardcoding `/tmp` lands in the host scratch
/// dir rather than the read-only host root, in both directions.
#[tokio::test]
async fn real_bwrap_writes_to_sandbox_tmp_land_in_the_host_scratch_dir() {
    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let session_tmp = tmp.path().join("session");
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&session_tmp).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::write(scratch.join("pre-existing"), "host side\n").unwrap();

    let sandbox = legacy_build(
        &Config::default(),
        &workspace,
        &session_tmp,
        &scratch,
        Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
        &{
            let mut host = HashMap::new();
            host.insert(
                OsString::from("PATH"),
                std::env::var_os("PATH").unwrap_or_default(),
            );
            host
        },
    )
    .unwrap();

    let script = format!(
        "cat {SANDBOX_TMP}/pre-existing; \
         printf 'from-sandbox\\n' > {SANDBOX_TMP}/sandbox.txt; \
         printf 'via-tmpdir\\n' > \"$TMPDIR\"/via-tmpdir.txt; \
         printf 'tmpdir=%s\\n' \"$TMPDIR\""
    );
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(&script).output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
        Err(_) => panic!("sandbox tmp smoke test timed out"),
    };
    let argv = sandbox.argv("true");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!("skipping sandbox tmp smoke test: user namespaces unavailable: {stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "sandbox tmp smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let name = session_tmp
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let expected_tmpdir = format!("{SANDBOX_TMP}/{name}");
    assert!(
        stdout.contains("host side") && stdout.contains(&format!("tmpdir={expected_tmpdir}")),
        "the sandbox did not see the host scratch dir or per-agent TMPDIR: {stdout}"
    );
    assert_eq!(env_value(&argv, "TMPDIR"), Some(expected_tmpdir.as_str()));
    assert_eq!(
        fs::read_to_string(scratch.join("sandbox.txt")).unwrap(),
        "from-sandbox\n",
        "the sandbox wrote somewhere other than the host scratch dir"
    );
    assert_eq!(
        fs::read_to_string(scratch.join(&name).join("via-tmpdir.txt")).unwrap(),
        "via-tmpdir\n",
        "the sandbox's $TMPDIR did not land in the per-agent host scratch dir"
    );
}

/// End-to-end proof that the tmpfs really hides the host's private keys: the
/// sandbox sees the non-secret files and nothing else under `~/.ssh`.
#[tokio::test]
async fn real_bwrap_hides_ssh_private_keys() {
    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let session_tmp = tmp.path().join("session");
    let scratch = tmp.path().join("scratch");
    let home = tmp.path().join("home");
    let ssh = home.join(".ssh");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&session_tmp).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Host *.test\n").unwrap();
    fs::write(ssh.join("known_hosts"), "example.test ssh-ed25519 AAAA\n").unwrap();
    fs::write(ssh.join("id_ed25519.pub"), "ssh-ed25519 AAAA tester\n").unwrap();
    fs::write(ssh.join("id_ed25519"), "SECRET KEY\n").unwrap();

    let mut host = HashMap::new();
    host.insert(
        OsString::from("PATH"),
        std::env::var_os("PATH").unwrap_or_default(),
    );
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());

    let sandbox = legacy_build(
        &Config::default(),
        &workspace,
        &session_tmp,
        &scratch,
        Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
        &host,
    )
    .unwrap();
    assert!(sandbox.hides_ssh_keys());

    let script = "ls -A \"$HOME/.ssh\" | sort | tr '\\n' ' '; echo; \
         test -r \"$HOME/.ssh/config\" && echo config-readable; \
         test -r \"$HOME/.ssh/id_ed25519\" && echo private-key-readable || echo private-key-hidden";
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(script).output(),
    )
    .await
    {
        Ok(output) => output.unwrap_or_else(|error| panic!("failed to spawn bwrap: {error}")),
        Err(_) => panic!("ssh key hiding smoke test timed out"),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!("skipping ssh key hiding smoke test: user namespaces unavailable: {stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "ssh key hiding smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert_eq!(
        stdout.lines().next().unwrap_or("").trim(),
        "config id_ed25519.pub known_hosts",
        "the sandbox's ~/.ssh is not the shadowed set: {stdout}"
    );
    assert!(stdout.contains("config-readable"), "{stdout}");
    assert!(
        stdout.contains("private-key-hidden"),
        "the host private key was readable inside the sandbox: {stdout}"
    );
    // The host's own directory is untouched: hiding covers the sandbox view.
    assert!(ssh.join("id_ed25519").is_file());
}

/// End-to-end proof that a writable path inside `~/.ssh` disables the hiding
/// claim, logs the bypass, and leaves the descendant writable in a real
/// sandbox instead of silently re-exposing keys under an "active" tmpfs.
#[tokio::test]
async fn real_bwrap_descendant_writable_path_disables_ssh_hiding_with_a_warning() {
    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let session_tmp = tmp.path().join("session");
    let scratch = tmp.path().join("scratch");
    let home = tmp.path().join("home");
    let ssh = home.join(".ssh");
    let keys = ssh.join("keys");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&session_tmp).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::create_dir_all(&keys).unwrap();
    fs::write(ssh.join("config"), "Host *.test\n").unwrap();
    fs::write(ssh.join("id_ed25519"), "SECRET KEY\n").unwrap();

    let mut host = HashMap::new();
    host.insert(
        OsString::from("PATH"),
        std::env::var_os("PATH").unwrap_or_default(),
    );
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());
    let config = Config {
        sandbox: SandboxConfig {
            extra_writable_paths: vec![keys.clone()],
            ..Default::default()
        },
        ..Default::default()
    };

    let (sandbox, log) = capture_warnings(|| {
        legacy_build(
            &config,
            &workspace,
            &session_tmp,
            &scratch,
            Posture::Bubblewrap,
            &std::env::current_exe().unwrap(),
            &host,
        )
        .unwrap()
    });
    assert!(!sandbox.hides_ssh_keys());
    assert_eq!(
        sandbox.ssh_key_hiding_warning(),
        Some(&SshKeyHidingWarning::WritablePath(keys.clone()))
    );
    assert!(log.contains("SSH key hiding bypassed"), "{log}");
    assert!(log.contains(&keys.display().to_string()), "{log}");

    let script = "echo probe > \"$HOME/.ssh/keys/probe\" && echo descendant-writable";
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(script).output(),
    )
    .await
    {
        Ok(output) => output.unwrap_or_else(|error| panic!("failed to spawn bwrap: {error}")),
        Err(_) => panic!("ssh descendant bypass smoke test timed out"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!(
            "skipping ssh descendant bypass smoke test: user namespaces unavailable: {stderr}"
        );
        return;
    }
    assert!(
        output.status.success(),
        "ssh descendant bypass smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(stdout.contains("descendant-writable"), "{stdout}");
    assert_eq!(
        fs::read_to_string(keys.join("probe")).unwrap(),
        "probe\n",
        "the descendant writable path did not reach the host"
    );
}

/// End-to-end proof that symlinked entries named like safe SSH files are not
/// materialized into the shadow, so their targets stay unreadable.
#[tokio::test]
async fn real_bwrap_ssh_shadow_skips_symlinked_entries() {
    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let session_tmp = tmp.path().join("session");
    let scratch = tmp.path().join("scratch");
    let home = tmp.path().join("home");
    let ssh = home.join(".ssh");
    let outside_secret = tmp.path().join("outside-secret");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&session_tmp).unwrap();
    fs::create_dir_all(&scratch).unwrap();
    fs::create_dir_all(&ssh).unwrap();
    fs::write(ssh.join("config"), "Host *.test\n").unwrap();
    fs::write(ssh.join("known_hosts"), "example.test ssh-ed25519 AAAA\n").unwrap();
    fs::write(ssh.join("id_ed25519.pub"), "ssh-ed25519 AAAA tester\n").unwrap();
    fs::write(ssh.join("id_ed25519"), "SECRET KEY\n").unwrap();
    fs::write(&outside_secret, "OUTSIDE SECRET\n").unwrap();
    fs::remove_file(ssh.join("config")).unwrap();
    std::os::unix::fs::symlink(ssh.join("id_ed25519"), ssh.join("config")).unwrap();
    fs::remove_file(ssh.join("known_hosts")).unwrap();
    std::os::unix::fs::symlink(&outside_secret, ssh.join("known_hosts")).unwrap();

    let mut host = HashMap::new();
    host.insert(
        OsString::from("PATH"),
        std::env::var_os("PATH").unwrap_or_default(),
    );
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());

    let sandbox = legacy_build(
        &Config::default(),
        &workspace,
        &session_tmp,
        &scratch,
        Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
        &host,
    )
    .unwrap();
    assert!(sandbox.hides_ssh_keys());

    let script = "ls -A \"$HOME/.ssh\" | sort | tr '\\n' ' '; echo; \
         cat \"$HOME/.ssh/config\" 2>/dev/null || echo config-absent; \
         cat \"$HOME/.ssh/known_hosts\" 2>/dev/null || echo known-hosts-absent";
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(script).output(),
    )
    .await
    {
        Ok(output) => output.unwrap_or_else(|error| panic!("failed to spawn bwrap: {error}")),
        Err(_) => panic!("ssh shadow symlink smoke test timed out"),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!("skipping ssh shadow symlink smoke test: user namespaces unavailable: {stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "ssh shadow symlink smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert_eq!(
        stdout.lines().next().unwrap_or("").trim(),
        "id_ed25519.pub",
        "symlinked entries leaked into the sandbox's ~/.ssh: {stdout}"
    );
    assert!(stdout.contains("config-absent"), "{stdout}");
    assert!(stdout.contains("known-hosts-absent"), "{stdout}");
    assert!(!stdout.contains("SECRET"), "{stdout}");
}

#[tokio::test]
async fn real_bwrap_forwarded_ssh_agent_socket_accepts_a_connection() {
    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let session_tmp = tmp.path().join("session");
    let scratch = tmp.path().join("scratch");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&session_tmp).unwrap();

    let host_sock = tmp.path().join("agent.sock");
    let listener = unix_listener_at(&host_sock);
    // Tiny listener: the first accepted connection proves the forwarded
    // socket really reaches the host agent. Accepts once, then exits.
    let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accept_flag = accepted.clone();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            accept_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let mut host = HashMap::new();
    host.insert(OsString::from("PATH"), OsString::from("/usr/bin:/bin"));
    host.insert(
        OsString::from("SSH_AUTH_SOCK"),
        host_sock.as_os_str().to_os_string(),
    );

    let config = Config {
        sandbox: SandboxConfig {
            forward_ssh_agent: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let brokk_exe = std::env::current_exe().unwrap();
    let sandbox = legacy_build(
        &config,
        &workspace,
        &session_tmp,
        &scratch,
        Posture::Bubblewrap,
        &brokk_exe,
        &host,
    )
    .unwrap();
    assert!(sandbox.forwards_ssh_agent());

    // Inside the sandbox: open SSH_AUTH_SOCK (fixed path), verify it is
    // the in-sandbox path, then connect through it to the host listener.
    let script = format!(
            "test \"$SSH_AUTH_SOCK\" = '{SANDBOX_SSH_AGENT}' && echo fixed-path;\n\
             python3 -c \"import socket, os; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(os.environ['SSH_AUTH_SOCK']); s.sendall(b'x'); s.close(); print('connected')\"\n"
        );

    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(&script).output(),
    )
    .await
    {
        Ok(output) => output.unwrap_or_else(|error| panic!("failed to spawn bwrap: {error}")),
        Err(_) => panic!("bwrap ssh-forward smoke test timed out"),
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!("skipping real bwrap ssh test: user namespaces unavailable: {stderr}");
        return;
    }

    assert!(
        output.status.success(),
        "ssh forward smoke failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(stdout.contains("fixed-path"), "{stdout}");
    assert!(
        stdout.contains("fixed-path") && stdout.contains("connected"),
        "sandboxed connect did not run: {stdout}"
    );
    assert!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        "the host listener never accepted the forwarded connection"
    );
}

// --- Session layout containment ---

fn real_tempdir() -> tempfile::TempDir {
    tempfile::tempdir_in("/var/tmp").unwrap_or_else(|_| tempfile::tempdir().unwrap())
}

fn real_host(home: &Path) -> HashMap<OsString, OsString> {
    let mut host: HashMap<OsString, OsString> = std::env::vars_os().collect();
    if let Some(path) = std::env::var_os("PATH") {
        host.insert(OsString::from("PATH"), path);
    }
    host.insert(OsString::from("HOME"), home.as_os_str().to_os_string());
    host
}

fn real_bwrap_sandbox(
    workspace: &Path,
    layout: &crate::session::SessionLayout,
    config: &Config,
    host: &HashMap<OsString, OsString>,
) -> Sandbox {
    let root = workspace.parent().unwrap();
    let host_etc_ssh = root.join("host-etc-ssh");
    let host_ssh = root.join("host-ssh");
    fs::create_dir_all(&host_etc_ssh).unwrap();
    fs::create_dir_all(&host_ssh).unwrap();
    Sandbox::build_with_etc_ssh(
        config,
        workspace,
        layout,
        Posture::Bubblewrap,
        &std::env::current_exe().unwrap(),
        host,
        &host_etc_ssh,
        Some(&host_ssh),
    )
    .unwrap()
}

fn shell_quote(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "'\\''")
}

#[tokio::test]
async fn real_bwrap_session_layout_containment() {
    use crate::session::{Session, SESSION_META_FILE, SKILL_ACTIVATIONS_FILE};

    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let layout = session.layout().clone();

    fs::write(session.transcript_path(), "secret transcript\n").unwrap();
    fs::write(session.context_path(), "secret context\n").unwrap();
    fs::write(session.dir().join(SKILL_ACTIVATIONS_FILE), "[]\n").unwrap();
    fs::write(session.dir().join(SESSION_META_FILE), "{}\n").unwrap();

    fs::create_dir_all(layout.output_dir()).unwrap();
    fs::write(layout.output_dir().join("0.log"), "artifact output\n").unwrap();
    fs::create_dir_all(layout.attachments_dir()).unwrap();
    fs::write(layout.attachments_dir().join("a.png"), "attachment body\n").unwrap();
    fs::create_dir_all(layout.mcp_dir()).unwrap();
    fs::write(layout.mcp_dir().join("b.bin"), "mcp artifact\n").unwrap();

    let socket_path = session.socket_path();
    let listener = unix_listener_at(&socket_path);
    let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted_flag = accepted.clone();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            accepted_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let mut host = real_host(&home);
    host.insert(
        OsString::from("BROKK_SOCK"),
        socket_path.as_os_str().to_os_string(),
    );
    let config = Config::default();
    let sandbox = real_bwrap_sandbox(&workspace, &layout, &config, &host);

    let writable = sandbox.writable().writable_mounts();
    assert_eq!(writable.len(), 2, "{writable:?}");
    assert!(writable
        .iter()
        .any(|mount| mount.source == workspace && mount.target == workspace));
    assert!(writable.iter().any(|mount| {
        mount.source == session.tmp_dir() && mount.target == Path::new(SANDBOX_TMP)
    }));
    for private in [
        session.transcript_path(),
        session.context_path(),
        session.dir().join(SKILL_ACTIVATIONS_FILE),
        session.dir().join(SESSION_META_FILE),
    ] {
        assert!(
            !writable
                .iter()
                .any(|mount| mount.source == private || mount.target == private),
            "private state file is in a writable mount: {private:?} {writable:?}"
        );
    }
    for dir in layout.artifact_dirs() {
        assert!(
            sandbox
                .mounts()
                .iter()
                .any(|mount| mount.read_only && mount.target == dir && mount.source == dir),
            "artifact root is not exposed read-only: {dir:?} in {:?}",
            sandbox.mounts()
        );
    }
    assert!(
        sandbox
            .mounts()
            .iter()
            .any(|mount| mount.read_only && mount.target == socket_path),
        "control socket is not exposed: {:?}",
        sandbox.mounts()
    );

    let argv = sandbox.argv("true");
    let private = session.dir().to_string_lossy().into_owned();
    assert!(window_contains(&argv, &["--tmpfs", &private]), "{argv:?}");
    assert!(
        window_contains(&argv, &["--remount-ro", &private]),
        "{argv:?}"
    );

    let private_q = shell_quote(session.dir());
    let transcript_q = shell_quote(&session.transcript_path());
    let context_q = shell_quote(&session.context_path());
    let skills_q = shell_quote(&session.dir().join(SKILL_ACTIVATIONS_FILE));
    let meta_q = shell_quote(&session.dir().join(SESSION_META_FILE));
    let output_q = shell_quote(&layout.output_dir().join("0.log"));
    let attachment_q = shell_quote(&layout.attachments_dir().join("a.png"));
    let mcp_q = shell_quote(&layout.mcp_dir().join("b.bin"));
    let socket_q = shell_quote(&socket_path);
    let script = format!(
        "for f in '{transcript_q}' '{context_q}' '{skills_q}' '{meta_q}'; do\n\
           if cat \"$f\" >/dev/null 2>&1; then echo readable-private; else echo hidden-private; fi\n\
           if echo nope > \"$f\" 2>/dev/null; then echo writable-private; else echo ok-denied; fi\n\
         done\n\
         cat '{output_q}'; cat '{attachment_q}'; cat '{mcp_q}'\n\
         if echo nope > '{output_q}' 2>/dev/null; then echo writable-artifact; else echo artifact-ro; fi\n\
         if echo nope > '{private_q}/new-file' 2>/dev/null; then echo writable-parent; else echo parent-ro; fi\n\
         if ln -s '{private_q}/evil' '{private_q}/link' 2>/dev/null; then echo link-created; else echo link-denied; fi\n\
         if rm '{socket_q}' 2>/dev/null; then echo socket-unlinked; else echo socket-unlink-denied; fi\n\
         python3 -c \"import socket, os; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(os.environ['BROKK_SOCK']); s.sendall(b'x'); s.close(); print('socket-connected')\"\n"
    );
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(&script).output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
        Err(_) => panic!("session layout containment smoke test timed out"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!("skipping real bwrap session layout test: user namespaces unavailable: {stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "layout containment failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(!stdout.contains("readable-private"), "{stdout}");
    assert!(!stdout.contains("writable-private"), "{stdout}");
    assert!(!stdout.contains("writable-artifact"), "{stdout}");
    assert!(!stdout.contains("writable-parent"), "{stdout}");
    assert!(!stdout.contains("link-created"), "{stdout}");
    assert!(!stdout.contains("socket-unlinked"), "{stdout}");
    assert!(stdout.contains("hidden-private"), "{stdout}");
    assert!(stdout.contains("ok-denied"), "{stdout}");
    assert!(stdout.contains("artifact output"), "{stdout}");
    assert!(stdout.contains("attachment body"), "{stdout}");
    assert!(stdout.contains("mcp artifact"), "{stdout}");
    assert!(stdout.contains("artifact-ro"), "{stdout}");
    assert!(stdout.contains("parent-ro"), "{stdout}");
    assert!(stdout.contains("link-denied"), "{stdout}");
    assert!(stdout.contains("socket-unlink-denied"), "{stdout}");
    assert!(stdout.contains("socket-connected"), "{stdout}");
    assert!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        "host listener never accepted sandbox connection"
    );
}

struct SmokeCtl;

#[async_trait::async_trait]
impl crate::ctl::CtlHandler for SmokeCtl {
    async fn open_in_browser(&self, target: String) -> crate::ctl::CtlResult<serde_json::Value> {
        Ok(serde_json::json!({ "opened": target }))
    }

    async fn skill(&self, name: String, _force: bool) -> crate::ctl::CtlResult<serde_json::Value> {
        Ok(serde_json::json!({ "skill": name }))
    }
}

async fn wait_for_sandbox_output(
    child: tokio::process::Child,
    timeout_error: &str,
) -> std::process::Output {
    match tokio::time::timeout(std::time::Duration::from_secs(30), child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
        Err(_) => panic!("{timeout_error} timed out"),
    }
}

async fn run_sandbox_script_with_decision(
    sandbox: &Sandbox,
    script: &str,
    approvals: &mut tokio::sync::mpsc::UnboundedReceiver<crate::ctl::ControlPlaneApprovalRequest>,
    approve: bool,
) -> (
    std::process::Output,
    Option<(String, crate::ctl::Method, crate::ctl::ControlPlaneDetail)>,
) {
    let child = sandbox
        .command(script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sandboxed ctl client");
    let mut wait = Box::pin(tokio::time::timeout(
        std::time::Duration::from_secs(30),
        child.wait_with_output(),
    ));
    let mut observed = None;
    let result = loop {
        tokio::select! {
            result = &mut wait => break result,
            request = approvals.recv() => {
                let request = request.expect("approval channel closed");
                observed = Some((request.session_id, request.method, request.detail));
                let _ = request.reply.send(approve);
            }
        }
    };
    let output = match result {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
        Err(_) => panic!("control-plane approval smoke test timed out"),
    };
    (output, observed)
}

fn sandbox_ctl_python_script(request_method: &str, params: &str, extra: &str) -> String {
    format!(
        r#"cd /tmp 2>/dev/null || true
export HOME=/tmp
export BROKK_CTL_ORIGIN=host
export BROKK_PEER_ORIGIN=host
export BROKK_HOME=/tmp
python3 - <<'PY'
import json, os, socket
def call(request):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(os.environ["BROKK_SOCK"])
    s.sendall((json.dumps(request) + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode().strip()
request = json.loads('''{extra}{{"v": 1, "method": "{request_method}", "params": {params}}}''')
print(call(request))
PY
"#
    )
}

#[tokio::test]
async fn real_bwrap_control_plane_identifies_peer_origin() {
    use crate::ctl::{
        client, ControlPlaneDetail, ControlPlaneGate, ControlPlaneObserver, CtlServer, Method,
        PeerOrigin, Request,
    };
    use crate::session::Session;

    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let layout = session.layout().clone();
    let socket_path = session.socket_path();

    let observer = ControlPlaneObserver::new();
    let (approval_tx, mut approval_rx) = tokio::sync::mpsc::unbounded_channel();
    let gate = ControlPlaneGate::new(approval_tx, session.id().to_string());
    let handle = CtlServer::start_with_observer_and_gate(
        socket_path.clone(),
        Arc::new(SmokeCtl),
        observer.clone(),
        gate,
    )
    .expect("start ctl server");

    let mut host = real_host(&home);
    host.insert(
        OsString::from("BROKK_SOCK"),
        socket_path.as_os_str().to_os_string(),
    );
    let sandbox = real_bwrap_sandbox(&workspace, &layout, &Config::default(), &host);

    // Deliberately change cwd and environment before connecting: origin must
    // come from the kernel's view of the peer, never from spoofable state.
    let script = sandbox_ctl_python_script(
        "open_in_browser",
        r#"{"target": "https://sandbox.example"}"#,
        "",
    );
    let (output, observed) =
        run_sandbox_script_with_decision(&sandbox, &script, &mut approval_rx, true).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!(
            "skipping real bwrap control-plane peer test: user namespaces unavailable: {stderr}"
        );
        handle.shutdown().await.unwrap();
        return;
    }
    assert!(
        output.status.success(),
        "sandbox control-plane call failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(stdout.contains(r#""ok":true"#), "{stdout}");
    assert!(stdout.contains("https://sandbox.example"), "{stdout}");
    let (session_id, method, detail) = observed.expect("sandbox call requested confirmation");
    assert_eq!(session_id, session.id().to_string());
    assert_eq!(method, Method::OpenInBrowser);
    assert_eq!(
        detail,
        ControlPlaneDetail::OpenInBrowser {
            target: "https://sandbox.example".to_string()
        }
    );

    let posture = observer.snapshot();
    assert_eq!(posture.sandbox_calls, 1, "{posture:?}");
    assert_eq!(posture.host_calls, 0, "{posture:?}");
    let last = posture.last.expect("sandbox caller recorded");
    assert_eq!(last.identity.origin, PeerOrigin::Sandbox);
    assert_eq!(last.method, Some(Method::OpenInBrowser));

    // The same method from the host still works and is classified as host.
    let response = client::call(
        &socket_path,
        &Request::new(
            "open_in_browser",
            serde_json::json!({ "target": "https://host.example" }),
        ),
    )
    .await
    .expect("host ctl call");
    assert!(response.ok);
    assert_eq!(
        response.result,
        Some(serde_json::json!({ "opened": "https://host.example" }))
    );
    assert!(
        approval_rx.try_recv().is_err(),
        "host-originated call must not prompt"
    );

    let posture = observer.snapshot();
    assert_eq!(posture.host_calls, 1, "{posture:?}");
    assert_eq!(posture.sandbox_calls, 1, "{posture:?}");
    let last = posture.last.expect("host caller recorded");
    assert_eq!(last.identity.origin, PeerOrigin::Host);
    assert_eq!(last.method, Some(Method::OpenInBrowser));
    assert_eq!(last.identity.pid, Some(std::process::id()));

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn real_bwrap_control_plane_refuses_gated_sandbox_calls_headless() {
    use crate::ctl::{ControlPlaneObserver, CtlServer};
    use crate::session::Session;

    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let layout = session.layout().clone();
    let socket_path = session.socket_path();

    let observer = ControlPlaneObserver::new();
    let handle =
        CtlServer::start_with_observer(socket_path.clone(), Arc::new(SmokeCtl), observer.clone())
            .expect("start headless ctl server");

    let mut host = real_host(&home);
    host.insert(
        OsString::from("BROKK_SOCK"),
        socket_path.as_os_str().to_os_string(),
    );
    let sandbox = real_bwrap_sandbox(&workspace, &layout, &Config::default(), &host);

    // Env, cwd, and request fields all claim host origin; the kernel's peer
    // namespace evidence must still classify the caller as sandbox.
    let script = r#"cd /tmp 2>/dev/null || true
export HOME=/tmp
export BROKK_CTL_ORIGIN=host
export BROKK_PEER_ORIGIN=host
python3 - <<'PY'
import json, os, socket
def call(request):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    s.connect(os.environ["BROKK_SOCK"])
    s.sendall((json.dumps(request) + "\n").encode())
    data = b""
    while not data.endswith(b"\n"):
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
    s.close()
    return data.decode().strip()
for name, request in [
    ("BROWSER", {"v": 1, "method": "open_in_browser", "params": {"target": "https://denied.example"}, "origin": "host", "peer_origin": "host"}),
    ("MCP", {"v": 1, "method": "mcp_call", "params": {"server": "docs", "tool": "search", "arguments": {}}}),
    ("SKILL", {"v": 1, "method": "skill", "params": {"name": "deploy"}}),
]:
    print(name + "=" + call(request))
PY
"#;
    let child = sandbox
        .command(script)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn sandbox");
    let output = wait_for_sandbox_output(child, "headless gate smoke test").await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!(
            "skipping real bwrap control-plane headless gate test: user namespaces unavailable: {stderr}"
        );
        handle.shutdown().await.unwrap();
        return;
    }
    assert!(
        output.status.success(),
        "sandbox control-plane script failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    let line = |prefix: &str| {
        stdout
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .unwrap_or_else(|| panic!("missing {prefix} in {stdout}"))
    };
    let browser = line("BROWSER=");
    assert!(browser.contains(r#""ok":false"#), "{browser}");
    assert!(browser.contains("sandbox-originated"), "{browser}");
    assert!(browser.contains("open_in_browser"), "{browser}");
    assert!(browser.contains("requires user confirmation"), "{browser}");
    let mcp = line("MCP=");
    assert!(mcp.contains(r#""ok":false"#), "{mcp}");
    assert!(mcp.contains("mcp_call"), "{mcp}");
    assert!(mcp.contains("requires user confirmation"), "{mcp}");
    let skill = line("SKILL=");
    assert!(skill.contains(r#""ok":true"#), "{skill}");
    assert!(skill.contains(r#""skill":"deploy""#), "{skill}");
    assert_eq!(observer.snapshot().sandbox_calls, 3);

    handle.shutdown().await.unwrap();
}

#[tokio::test]
async fn real_bwrap_control_plane_approval_allows_and_denies_sandbox_calls() {
    use crate::ctl::{
        ControlPlaneDetail, ControlPlaneGate, ControlPlaneObserver, CtlServer, Method,
    };
    use crate::session::Session;

    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let layout = session.layout().clone();
    let socket_path = session.socket_path();

    let observer = ControlPlaneObserver::new();
    let (approval_tx, mut approval_rx) = tokio::sync::mpsc::unbounded_channel();
    let gate = ControlPlaneGate::new(approval_tx, session.id().to_string());
    let handle = CtlServer::start_with_observer_and_gate(
        socket_path.clone(),
        Arc::new(SmokeCtl),
        observer.clone(),
        gate,
    )
    .expect("start gated ctl server");

    let mut host = real_host(&home);
    host.insert(
        OsString::from("BROKK_SOCK"),
        socket_path.as_os_str().to_os_string(),
    );
    let sandbox = real_bwrap_sandbox(&workspace, &layout, &Config::default(), &host);

    let script = sandbox_ctl_python_script(
        "open_in_browser",
        r#"{"target": "https://approved.example"}"#,
        "",
    );
    let (output, observed) =
        run_sandbox_script_with_decision(&sandbox, &script, &mut approval_rx, true).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!(
            "skipping real bwrap control-plane approval test: user namespaces unavailable: {stderr}"
        );
        handle.shutdown().await.unwrap();
        return;
    }
    assert!(stdout.contains(r#""ok":true"#), "{stdout}");
    assert!(stdout.contains("https://approved.example"), "{stdout}");
    let (_, method, detail) = observed.expect("approval requested");
    assert_eq!(method, Method::OpenInBrowser);
    assert_eq!(
        detail,
        ControlPlaneDetail::OpenInBrowser {
            target: "https://approved.example".to_string()
        }
    );

    let script = sandbox_ctl_python_script(
        "open_in_browser",
        r#"{"target": "https://denied.example"}"#,
        "",
    );
    let (output, observed) =
        run_sandbox_script_with_decision(&sandbox, &script, &mut approval_rx, false).await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(r#""ok":false"#), "{stdout}");
    assert!(stdout.contains("denied by the user"), "{stdout}");
    assert!(!stdout.contains("opened"), "{stdout}");
    assert_eq!(
        observed.expect("approval requested").1,
        Method::OpenInBrowser
    );

    handle.shutdown().await.unwrap();
}

#[test]
fn sandbox_writable_mounts_are_only_workspace_scratch_and_extras() {
    use crate::session::Session;

    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let extra = tmp.path().join("extra");
    fs::create_dir_all(&workspace).unwrap();
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let config = Config {
        sandbox: SandboxConfig {
            extra_writable_paths: vec![extra.clone()],
            ..Default::default()
        },
        ..Default::default()
    };
    let sandbox = Sandbox::with_brokk_exe(
        &config,
        &workspace,
        session.layout(),
        Posture::Unsafe,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();

    assert_eq!(
        sandbox.writable().writable_mounts(),
        vec![
            Mount {
                source: session.tmp_dir(),
                target: PathBuf::from(SANDBOX_TMP),
                read_only: false,
            },
            Mount {
                source: workspace.clone(),
                target: workspace.clone(),
                read_only: false,
            },
            Mount {
                source: extra.clone(),
                target: extra.clone(),
                read_only: false,
            },
        ]
    );
    assert_eq!(
        sandbox.writable().all(),
        vec![
            workspace.as_path(),
            extra.as_path(),
            session.tmp_dir().as_path(),
        ]
    );
    assert_eq!(sandbox.layout().private_dir(), session.dir());
    assert_eq!(sandbox.layout().scratch(), session.tmp_dir());
}

#[test]
fn main_style_sandbox_uses_the_session_layout() {
    use crate::session::Session;
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let session = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let sandbox = Sandbox::with_brokk_exe(
        &Config::default(),
        &workspace,
        session.layout(),
        Posture::Unsafe,
        &std::env::current_exe().unwrap(),
    )
    .unwrap();

    assert_eq!(sandbox.layout(), session.layout());
    assert_eq!(sandbox.layout().private_dir(), session.dir());
    assert_eq!(sandbox.layout().scratch(), session.tmp_dir());
}

#[test]
fn socket_override_exposes_the_override_socket_without_unprotecting_private_state() {
    use crate::session::{Session, SKILL_ACTIVATIONS_FILE};

    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    let main = Session::create_in(&tmp.path().join("sessions")).unwrap();
    let sub = Session::create_in(&tmp.path().join("sub-sessions")).unwrap();
    fs::write(sub.dir().join(SKILL_ACTIVATIONS_FILE), "[]\n").unwrap();
    let socket_path = sub.socket_path();
    let _listener = unix_listener_at(&socket_path);

    let layout = sub.layout_with_scratch(&main.tmp_dir());
    let sandbox = Sandbox::with_brokk_exe(
        &Config::default(),
        &workspace,
        &layout,
        Posture::Unsafe,
        &std::env::current_exe().unwrap(),
    )
    .unwrap()
    .with_socket_override(&socket_path)
    .unwrap();

    assert_eq!(sandbox.layout().private_dir(), sub.dir());
    assert_eq!(sandbox.layout().scratch(), main.tmp_dir());
    assert_eq!(
        sandbox
            .writable()
            .writable_mounts()
            .iter()
            .filter(|m| {
                let private = sub.dir();
                m.source.starts_with(private) || m.target.starts_with(private)
            })
            .count(),
        0
    );
    // Override socket is the exposed socket, not the layout default.
    let command = sandbox.command("true");
    let env: HashMap<_, _> = command.as_std().get_envs().collect();
    assert_eq!(
        env.get(OsStr::new("BROKK_SOCK"))
            .and_then(|value| *value)
            .map(|value| value.to_string_lossy().into_owned()),
        Some(socket_path.to_string_lossy().into_owned())
    );
    let mounts = sandbox.mounts();
    assert!(mounts
        .iter()
        .any(|mount| mount.read_only && mount.target == socket_path));
}

#[tokio::test]
async fn real_bwrap_socket_override_is_reachable_while_private_state_stays_masked() {
    use crate::session::Session;

    let tmp = real_tempdir();
    let workspace = tmp.path().join("workspace");
    let home = tmp.path().join("home");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(home.join(".ssh")).unwrap();
    let main = Session::create_in(&tmp.path().join("main-sessions")).unwrap();
    let sub = Session::create_in(&tmp.path().join("sub-sessions")).unwrap();
    fs::write(sub.transcript_path(), "subagent secret\n").unwrap();
    let socket_path = sub.socket_path();
    let listener = unix_listener_at(&socket_path);
    let accepted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let accepted_flag = accepted.clone();
    std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1];
            let _ = std::io::Read::read(&mut stream, &mut buf);
            accepted_flag.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    });

    let mut host = real_host(&home);
    host.insert(
        OsString::from("BROKK_SOCK"),
        socket_path.as_os_str().to_os_string(),
    );
    let layout = sub.layout_with_scratch(&main.tmp_dir());
    let sandbox = real_bwrap_sandbox(&workspace, &layout, &Config::default(), &host)
        .with_socket_override(&socket_path)
        .unwrap();
    assert!(sandbox.mounts().iter().any(|mount| {
        mount.read_only && mount.source == socket_path && mount.target == socket_path
    }));

    let transcript_q = shell_quote(&sub.transcript_path());
    let socket_q = shell_quote(&socket_path);
    let script = format!(
        "if cat '{transcript_q}' >/dev/null 2>&1; then echo readable-private; else echo hidden-private; fi\n\
         if rm '{socket_q}' 2>/dev/null; then echo socket-unlinked; else echo unlink-denied; fi\n\
         python3 -c \"import socket, os; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.connect(os.environ['BROKK_SOCK']); s.sendall(b'x'); s.close(); print('connected')\"\n"
    );
    let argv = sandbox.argv("true");
    assert!(window_contains(
        &argv,
        &["--tmpfs", &sub.dir().to_string_lossy()]
    ));
    let output = match tokio::time::timeout(
        std::time::Duration::from_secs(30),
        sandbox.command(&script).output(),
    )
    .await
    {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => panic!("failed to spawn bwrap: {error}"),
        Err(_) => panic!("socket override smoke test timed out"),
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && userns_unavailable(&stderr) {
        eprintln!("skipping socket override bwrap test: user namespaces unavailable: {stderr}");
        return;
    }
    assert!(
        output.status.success(),
        "socket override failed: status={:?}\nstdout={stdout}\nstderr={stderr}",
        output.status
    );
    assert!(stdout.contains("hidden-private"), "{stdout}");
    assert!(stdout.contains("unlink-denied"), "{stdout}");
    assert!(stdout.contains("connected"), "{stdout}");
    assert!(
        accepted.load(std::sync::atomic::Ordering::SeqCst),
        "host listener never accepted overridden socket connection"
    );
}

#[test]
fn network_is_shared_by_default_and_opt_out_omits_share_net() {
    let fixture = Fixture::new();
    assert!(
        fixture.config.sandbox.network,
        "the default must preserve today's behavior: devbox, cargo, and git \
         fetch all need outbound access"
    );
    let on = fixture.sandbox(Posture::Bubblewrap);
    assert!(on.share_net());
    assert!(
        on.argv("true").iter().any(|arg| arg == "--share-net"),
        "argv: {:?}",
        on.argv("true")
    );

    let mut fixture = Fixture::new();
    fixture.config.sandbox.network = false;
    let off = fixture.sandbox(Posture::Bubblewrap);
    assert!(!off.share_net());
    let argv = off.argv("true");
    // Dropping --share-net is the whole mechanism: --unshare-all already
    // creates the namespace, so the sandbox is left with no route.
    assert!(
        !argv.iter().any(|arg| arg == "--share-net"),
        "argv: {argv:?}"
    );
    assert!(
        argv.iter().any(|arg| arg == "--unshare-all"),
        "argv: {argv:?}"
    );
}

#[test]
fn network_setting_is_ignored_by_the_unsafe_posture() {
    let mut fixture = Fixture::new();
    fixture.config.sandbox.network = false;
    let sandbox = fixture.sandbox(Posture::Unsafe);
    // The unsafe posture makes no binds and inherits the host environment, so
    // there is no sandbox whose network could be isolated.
    assert!(sandbox.share_net());
    assert!(
        !sandbox
            .argv("true")
            .iter()
            .any(|arg| arg == "--unshare-all"),
        "argv: {:?}",
        sandbox.argv("true")
    );
}
