//! `machines`: the paired devices, read from the trust store and the note of
//! where each worker was last seen. It writes nothing and changes no trust.

use serde_json::{json, Value};

use super::error::ToolError;
use super::tools::NoArguments;
use crate::{seen, trust};

pub fn list(_: NoArguments) -> Result<Value, ToolError> {
    let unreadable = |e: anyhow::Error| {
        ToolError::failed(format!(
            "cannot read the paired devices: {e:#}. Check them with: xcom trust list"
        ))
    };
    let path = trust::store_path().map_err(unreadable)?;
    let store = trust::TrustStore::load(&path).map_err(unreadable)?;
    let notes = seen::path().map(|p| seen::load(&p)).unwrap_or_default();
    let devices: Vec<Value> = store
        .peers()
        .iter()
        .map(|peer| {
            json!({
                "name": peer.name,
                "device_id": peer.id.to_string(),
                "roles": peer.roles.iter().map(|r| r.label()).collect::<Vec<_>>(),
                "paired_via": peer.made.map(|m| m.how.label()),
                "paired_unix": peer.made.map(|m| m.at),
                "last_seen_address": notes.spot(&peer.id).map(|s| format!("{}:{}", s.address, s.port)),
            })
        })
        .collect();
    Ok(json!({"devices": devices}))
}
