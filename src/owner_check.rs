//! Owner check: the operating system confirms that the person at the machine is its owner.
//!
//! Used before a guardrail is weakened (`guardrails.rs`): an agent can drive a browser or click
//! a window, it cannot pass Touch ID or type the session password it does not know.
//!
//! - macOS: LocalAuthentication, policy `deviceOwnerAuthentication`: Touch ID or an Apple
//!   Watch when there is one, else the session password.
//! - Other systems: no owner check yet. `available` says so, and callers refuse what an agent
//!   asks instead of falling back on a weaker confirmation.

use std::time::Duration;

/// How the owner check ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerAnswer {
    /// The owner confirmed.
    Verified,
    /// Cancelled, failed or timed out: the reason, for the log and the caller.
    Refused(String),
    /// No owner check on this machine (no session password, unsupported system).
    Unavailable(String),
}

/// Whether this machine can check its owner right now. `Err`: why not.
pub fn available() -> Result<(), String> {
    imp::available()
}

/// Asks the owner to confirm `reason` (shown by the system: "McpHub is trying to <reason>").
/// Blocks until the owner answers or `timeout` passes.
pub fn verify_blocking(reason: &str, timeout: Duration) -> OwnerAnswer {
    imp::verify(reason, timeout)
}

#[cfg(target_os = "macos")]
mod imp {
    use super::OwnerAnswer;
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSError, NSString};
    use objc2_local_authentication::{LAContext, LAPolicy};
    use std::sync::mpsc;
    use std::time::Duration;

    const POLICY: LAPolicy = LAPolicy::DeviceOwnerAuthentication;

    fn error_text(error: &NSError) -> String {
        error.localizedDescription().to_string()
    }

    pub fn available() -> Result<(), String> {
        // SAFETY: a fresh context used on this thread only; the call has no other precondition.
        let context = unsafe { LAContext::new() };
        // SAFETY: plain query on a valid context.
        unsafe { context.canEvaluatePolicy_error(POLICY) }.map_err(|e| error_text(&e))
    }

    pub fn verify(reason: &str, timeout: Duration) -> OwnerAnswer {
        // SAFETY: a fresh context, kept alive until the reply or the timeout below.
        let context = unsafe { LAContext::new() };
        // SAFETY: plain query on a valid context.
        if let Err(e) = unsafe { context.canEvaluatePolicy_error(POLICY) } {
            return OwnerAnswer::Unavailable(error_text(&e));
        }
        let (send, receive) = mpsc::channel::<Result<(), String>>();
        let reply = RcBlock::new(move |ok: Bool, error: *mut NSError| {
            let outcome = if ok.as_bool() {
                Ok(())
            } else {
                // SAFETY: LocalAuthentication passes a valid NSError, or null, with a failure.
                let text = unsafe { error.as_ref() }
                    .map(error_text)
                    .unwrap_or_else(|| "owner check failed".to_string());
                Err(text)
            };
            let _ = send.send(outcome);
        });
        let reason = NSString::from_str(reason);
        // SAFETY: the reply block only sends on a channel, which may happen on any thread.
        unsafe { context.evaluatePolicy_localizedReason_reply(POLICY, &reason, &reply) };
        let answer = match receive.recv_timeout(timeout) {
            Ok(Ok(())) => OwnerAnswer::Verified,
            Ok(Err(why)) => OwnerAnswer::Refused(why),
            Err(_) => OwnerAnswer::Refused("no answer in time".to_string()),
        };
        // SAFETY: closes a prompt still open after a timeout; no effect once answered.
        unsafe { context.invalidate() };
        answer
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::OwnerAnswer;
    use std::time::Duration;

    const NONE: &str =
        "no owner check on this system yet (Touch ID or the session password on macOS only)";

    pub fn available() -> Result<(), String> {
        Err(NONE.to_string())
    }

    pub fn verify(_reason: &str, _timeout: Duration) -> OwnerAnswer {
        OwnerAnswer::Unavailable(NONE.to_string())
    }
}
