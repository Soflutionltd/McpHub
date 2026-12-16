//! Opaque per-daemon correlation. Never grant permissions from a trace or a client label.
use crate::tenant::CallOrigin;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

tokio::task_local! { static CURRENT: Option<Trace>; }

#[derive(Clone)]
pub struct Trace {
    pub session: String,
    id: String,
    parent: Option<String>,
    step: Option<u64>,
    started: Instant,
    measured: Arc<Mutex<Phases>>,
}

#[derive(Default, serde::Serialize)]
struct Phases {
    policy_ms: u64,
    queue_ms: u64,
    startup_ms: u64,
    exchange_ms: u64,
    human_ms: u64,
    prepare_ms: u64,
}

pub enum Phase {
    Policy,
    Queue,
    Startup,
    Exchange,
    Human,
    Prepare,
}

pub fn current() -> Option<Trace> {
    CURRENT.try_with(Clone::clone).ok().flatten()
}

pub async fn scope<F: std::future::Future>(trace: Option<Trace>, call: F) -> F::Output {
    CURRENT.scope(trace, call).await
}

pub fn elapsed(phase: Phase, since: Instant) {
    if let Some(trace) = current() {
        let mut m = trace
            .measured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let field = match phase {
            Phase::Policy => &mut m.policy_ms,
            Phase::Queue => &mut m.queue_ms,
            Phase::Startup => &mut m.startup_ms,
            Phase::Exchange => &mut m.exchange_ms,
            Phase::Human => &mut m.human_ms,
            Phase::Prepare => &mut m.prepare_ms,
        };
        *field += since.elapsed().as_millis() as u64;
    }
}

fn opaque(parts: &[&[u8]]) -> Option<String> {
    static SALT: OnceLock<Option<[u8; 32]>> = OnceLock::new();
    let salt = SALT
        .get_or_init(|| {
            let mut buf = [0; 32];
            getrandom::fill(&mut buf).ok().map(|()| buf)
        })
        .as_ref()?;
    let mut hash = Sha256::new();
    hash.update(salt);
    for part in parts {
        hash.update(part.len().to_le_bytes());
        hash.update(part);
    }
    Some(format!("{:x}", hash.finalize())[..32].to_owned())
}

static BASE: OnceLock<Instant> = OnceLock::new();

pub fn new(origin: &CallOrigin, tenant: Option<&str>, args: &Value) -> Option<Trace> {
    let identity = origin.session.as_ref()?;
    let path = origin
        .working_dir
        .as_ref()
        .or(origin.cwd.as_ref())?
        .canonicalize()
        .ok()?;
    let session = opaque(&[
        identity.id.as_bytes(),
        path.as_os_str().as_encoded_bytes(),
        tenant.unwrap_or_default().as_bytes(),
    ])?;
    let mut random = [0; 16];
    getrandom::fill(&mut random).ok()?;
    let id = opaque(&[&random])?;
    let (parent, step) = if let Some(batch) = args
        .pointer("/_mcphub_context/batch")
        .and_then(Value::as_u64)
    {
        (
            opaque(&[session.as_bytes(), &batch.to_le_bytes()]),
            args.pointer("/_mcphub_context/step")
                .and_then(Value::as_u64),
        )
    } else if let Some(parent) = current().filter(|t| t.session == session) {
        (
            Some(parent.id),
            args.get("_script_step").and_then(Value::as_u64),
        )
    } else {
        (None, None)
    };
    BASE.get_or_init(Instant::now);
    Some(Trace {
        session,
        id,
        parent,
        step,
        started: Instant::now(),
        measured: Default::default(),
    })
}

pub fn fields() -> Option<Value> {
    let trace = current()?;
    let started_ms = trace
        .started
        .saturating_duration_since(*BASE.get_or_init(|| trace.started))
        .as_millis() as u64;
    let phases = trace
        .measured
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Some(
        json!({"session":trace.session,"call_id":trace.id,"parent_id":trace.parent,"step":trace.step,
        "started_ms":started_ms,"elapsed_ms":trace.started.elapsed().as_millis() as u64,"phases":&*phases}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn anonymous_sessions_are_scoped_and_never_serialize_input() {
        let mut args =
            json!({"_mcphub_context":{"session":"private-marker","cwd":std::env::temp_dir()}});
        let origin = CallOrigin::from_args(&args);
        let first = new(&origin, None, &args).unwrap();
        assert_ne!(
            first.session,
            new(&origin, Some("other"), &args).unwrap().session
        );
        args["_mcphub_context"]["session"] = json!("second");
        assert_ne!(
            first.session,
            new(&CallOrigin::from_args(&args), None, &args)
                .unwrap()
                .session
        );
        assert!(new(&CallOrigin::default(), None, &args).is_none());
        scope(Some(first.clone()), async {
            let child = new(&origin, None, &json!({"_script_step":1})).unwrap();
            assert_eq!(child.parent.as_deref(), Some(first.id.as_str()));
            assert!(!fields().unwrap().to_string().contains("private-marker"));
        })
        .await;
    }
}
