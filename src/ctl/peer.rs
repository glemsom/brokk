//! Kernel-backed identification of control-plane callers.
//!
//! The control socket is reachable from inside the sandbox because the
//! sandbox runs as the same uid. Origin is therefore decided from kernel
//! evidence only: `SO_PEERCRED` gives the peer's effective uid and pid, and
//! the peer's `/proc/<pid>/ns/user` namespace identity is compared with the
//! server's own. A caller in the host user namespace is [`PeerOrigin::Host`];
//! any other user namespace is [`PeerOrigin::Sandbox`]. Environment, working
//! directory, and request fields are never consulted, so the caller cannot
//! influence the result.
//!
//! Every same-uid accepted connection is recorded in a shared
//! [`ControlPlaneObserver`] so the trust rail can show the latest caller and
//! per-origin counts in-session.

use std::fmt;
use std::os::unix::fs::MetadataExt;
use std::sync::{Arc, Mutex};

use tokio::net::UnixStream;

use crate::ctl::proto::Method;

/// Whether an accepted control-plane caller came from the host or a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerOrigin {
    /// Shares the server's user namespace (the user's terminal or host child).
    Host,
    /// Runs in a different user namespace (a bwrap sandbox or nested one).
    Sandbox,
    /// The kernel evidence could not be read; treat conservatively in gates.
    Unknown,
}

impl PeerOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Sandbox => "sandbox",
            Self::Unknown => "unknown",
        }
    }

    /// Upper-case label for the trust rail.
    pub fn label(self) -> &'static str {
        match self {
            Self::Host => "HOST",
            Self::Sandbox => "SANDBOX",
            Self::Unknown => "UNKNOWN",
        }
    }
}

impl fmt::Display for PeerOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Kernel-identified attributes of one control-plane peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerIdentity {
    pub origin: PeerOrigin,
    /// Peer pid as seen from the server's pid namespace, when reported.
    pub pid: Option<u32>,
    pub uid: u32,
}

/// One accepted caller as recorded for the trust rail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlPlaneCaller {
    pub origin: PeerOrigin,
    pub pid: Option<u32>,
    pub uid: u32,
    /// Canonical method name once the request parsed; `None` for a caller
    /// that disconnected, sent a malformed request, or used an unknown method.
    pub method: Option<Method>,
}

/// Recorded control-plane caller posture shared by every server in a session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ControlPlanePosture {
    /// Most recently accepted caller.
    pub last: Option<ControlPlaneCaller>,
    pub host_calls: u64,
    pub sandbox_calls: u64,
    pub unknown_calls: u64,
}

impl ControlPlanePosture {
    pub fn total_calls(&self) -> u64 {
        self.host_calls
            .saturating_add(self.sandbox_calls)
            .saturating_add(self.unknown_calls)
    }

    pub fn is_empty(&self) -> bool {
        self.total_calls() == 0
    }
}

/// Identity of a recorded acceptance, used to attach the parsed method without
/// letting concurrent connections overwrite each other's observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObservationId(u64);

#[derive(Debug, Default)]
struct ObserverState {
    posture: ControlPlanePosture,
    last_id: u64,
    next_id: u64,
}

/// Shared, thread-safe recorder of accepted control-plane callers.
#[derive(Debug, Clone, Default)]
pub struct ControlPlaneObserver {
    state: Arc<Mutex<ObserverState>>,
}

impl ControlPlaneObserver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a same-uid accepted connection and returns its observation id.
    pub fn record_accepted(&self, identity: &PeerIdentity) -> ObservationId {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.next_id = state.next_id.wrapping_add(1);
        let id = state.next_id;
        state.last_id = id;
        match identity.origin {
            PeerOrigin::Host => state.posture.host_calls += 1,
            PeerOrigin::Sandbox => state.posture.sandbox_calls += 1,
            PeerOrigin::Unknown => state.posture.unknown_calls += 1,
        }
        state.posture.last = Some(ControlPlaneCaller {
            origin: identity.origin,
            pid: identity.pid,
            uid: identity.uid,
            method: None,
        });
        ObservationId(id)
    }

    /// Attaches the parsed method to the observation if it is still the latest.
    pub fn record_method(&self, observation: ObservationId, method: Method) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.last_id != observation.0 {
            return;
        }
        if let Some(last) = state.posture.last.as_mut() {
            last.method = Some(method);
        }
    }

    pub fn snapshot(&self) -> ControlPlanePosture {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .posture
            .clone()
    }
}

/// Outcome of kernel peer checks on an accepted connection.
pub(crate) enum PeerCheck {
    /// Different effective uid (or unavailable credentials): close silently.
    Rejected,
    /// Same effective uid, classified from kernel evidence.
    Accepted { identity: PeerIdentity },
}

/// Checks the connecting peer's effective uid and classifies its origin.
pub(crate) fn identify_peer(stream: &UnixStream, current_uid: u32) -> PeerCheck {
    let cred = match stream.peer_cred() {
        Ok(cred) => cred,
        Err(_) => return PeerCheck::Rejected,
    };
    if cred.uid() != current_uid {
        return PeerCheck::Rejected;
    }
    let pid = cred.pid().filter(|pid| *pid > 0).map(|pid| pid as u32);
    let origin = match pid {
        Some(pid) => origin_for_pid(pid),
        None => PeerOrigin::Unknown,
    };
    PeerCheck::Accepted {
        identity: PeerIdentity {
            origin,
            pid,
            uid: cred.uid(),
        },
    }
}

fn origin_for_pid(pid: u32) -> PeerOrigin {
    let self_ns = match std::fs::metadata("/proc/self/ns/user") {
        Ok(metadata) => metadata,
        Err(_) => return PeerOrigin::Unknown,
    };
    let peer_ns = match std::fs::metadata(format!("/proc/{pid}/ns/user")) {
        Ok(metadata) => metadata,
        Err(_) => return PeerOrigin::Unknown,
    };
    if (self_ns.dev(), self_ns.ino()) == (peer_ns.dev(), peer_ns.ino()) {
        PeerOrigin::Host
    } else {
        PeerOrigin::Sandbox
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_process_shares_the_host_user_namespace() {
        assert_eq!(
            origin_for_pid(std::process::id()),
            PeerOrigin::Host,
            "the test process must classify as host-originated"
        );
    }

    #[test]
    fn unreadable_peer_namespace_is_unknown() {
        // Pid 0 is never a valid /proc entry with a user namespace.
        assert_eq!(origin_for_pid(0), PeerOrigin::Unknown);
    }

    #[test]
    fn observer_tracks_counts_and_latest_method() {
        let observer = ControlPlaneObserver::new();
        let host = PeerIdentity {
            origin: PeerOrigin::Host,
            pid: Some(1),
            uid: 1000,
        };
        let first = observer.record_accepted(&host);
        observer.record_method(first, Method::OpenInBrowser);

        let sandbox = PeerIdentity {
            origin: PeerOrigin::Sandbox,
            pid: Some(2),
            uid: 1000,
        };
        let second = observer.record_accepted(&sandbox);
        // A late method update from an older connection must not stick to the
        // newer caller.
        observer.record_method(first, Method::Compact);
        observer.record_method(second, Method::Skill);

        let posture = observer.snapshot();
        assert_eq!(posture.host_calls, 1);
        assert_eq!(posture.sandbox_calls, 1);
        assert_eq!(posture.unknown_calls, 0);
        assert_eq!(posture.total_calls(), 2);
        let last = posture.last.expect("last caller");
        assert_eq!(last.origin, PeerOrigin::Sandbox);
        assert_eq!(last.pid, Some(2));
        assert_eq!(last.method, Some(Method::Skill));
    }
}
