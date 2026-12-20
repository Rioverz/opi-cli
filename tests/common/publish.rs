//! Discovery files of an opi-hub, for tests and the fake hub example

use std::path::Path;

use opi_cli::life::HUB_LOCK_FILE;
use opi_protocol::{DISCOVERY_FILE, RPC_API_VERSION};
use serde_json::json;

/// Lock and discovery record of a hub at endpoint in a data root
pub fn publish(data: &Path, pid: u32, started_at: u64, endpoint: &str) {
    std::fs::write(data.join(HUB_LOCK_FILE), format!("{pid} 0\n")).unwrap();
    let record = json!({
        "pid": pid,
        "endpoint": endpoint,
        "api_version": RPC_API_VERSION,
        "started_at_ms": started_at,
    });
    std::fs::write(data.join(DISCOVERY_FILE), record.to_string()).unwrap();
}
