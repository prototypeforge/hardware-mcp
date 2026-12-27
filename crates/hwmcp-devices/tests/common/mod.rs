//! What the tests of every device share.
#![allow(dead_code, unused_imports)]

pub use std::collections::BTreeMap;
pub use std::path::PathBuf;
pub use std::time::Duration;

pub use hwmcp_core::Error;
pub use hwmcp_driver::Registry;
pub use hwmcp_session::transcript::Transcript;
pub use hwmcp_session::{replay, ActuatePolicy, Bound, Limit, Policy, RawPolicy, SessionManager};
pub use serde_json::{json, Map, Value};

/// The fake instruments in these tests listen on this computer.
pub fn lab(mut policy: Policy) -> Policy {
    policy
        .connect
        .extend(["127.0.0.1".to_string(), "localhost".to_string()]);
    policy
}

pub fn args(value: Value) -> Map<String, Value> {
    value.as_object().unwrap().clone()
}

pub fn open() -> Policy {
    Policy::new(RawPolicy::All, ActuatePolicy::Allow)
}

pub fn manager() -> SessionManager {
    SessionManager::new(Registry::builtin().unwrap(), lab(open()))
}

pub fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hwmcp-breadth-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

pub fn instrument_error(result: Result<impl std::fmt::Debug, Error>) -> String {
    match result {
        Err(Error::Instrument(errors)) => format!("{errors:?}"),
        other => panic!("expected an instrument error, got {other:?}"),
    }
}

pub fn text(result: hwmcp_core::Result<hwmcp_session::Invocation>) -> String {
    result.unwrap().value.unwrap().as_str().unwrap().to_owned()
}

pub async fn ask(manager: &SessionManager, id: &str, given: serde_json::Value) -> serde_json::Value {
    let answer = manager
        .invoke("la", id, &args(given))
        .await
        .unwrap_or_else(|e| panic!("{id}: {e}"));
    let text = answer.value.as_ref().and_then(|v| v.as_str()).unwrap_or("null");
    serde_json::from_str(text).unwrap_or_else(|_| json!(text))
}

pub async fn refused(manager: &SessionManager, id: &str, given: serde_json::Value) -> String {
    let e = manager.invoke("la", id, &args(given)).await.unwrap_err();
    e.to_string()
}
