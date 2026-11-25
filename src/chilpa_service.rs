//! Reads from Chilpa's own service (api.chilpa.app), made by Chilpa.
//!
//! The service answers official builds, which sign each request with a key
//! the plugin never holds. So the plugin does not go out for these: it asks
//! the host with `services.get`, and the host makes the request and signs
//! it. A host without that operation (Chilpa before it existed, or a build
//! that is not Chilpa) cannot read Tidal for the importer.

use std::sync::OnceLock;
use std::time::Duration;

use serde_json::{json, Value};

use crate::broker::Host;
use crate::errors::PlaylistImportError;

static HOST: OnceLock<Host> = OnceLock::new();

/// How many times a read waits out the service's rate limit before it gives up.
const RETRIES: usize = 3;
/// The longest wait between two tries; the service's window is a minute.
const LONGEST_WAIT_S: u64 = 60;

/// Hands the connection to Chilpa over, once, when the plugin starts.
pub fn connect(host: Host) {
    let _ = HOST.set(host);
}

/// One read: `path` under the service, such as `/tidal/tracks`, and its
/// query as text values. The reply's JSON body, or why there is none.
pub async fn get(path: &str, query: Value) -> Result<Value, PlaylistImportError> {
    let host = HOST
        .get()
        .ok_or_else(|| PlaylistImportError::Http("Chilpa is not connected.".into()))?;
    for attempt in 0..=RETRIES {
        let reply = host
            .call("services.get", json!({"path": path, "query": query}))
            .await
            .map_err(|why| PlaylistImportError::Http(unavailable(&why)))?;
        let status = reply["status"].as_u64().unwrap_or(0);
        let body = reply["body"].as_str().unwrap_or_default();
        if status == 429 && attempt < RETRIES {
            tokio::time::sleep(retry_after(body)).await;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(PlaylistImportError::Http(format!(
                "Chilpa's service answered {status}: {}",
                body.chars().take(300).collect::<String>()
            )));
        }
        return serde_json::from_str(body).map_err(|e| PlaylistImportError::Parse(e.to_string()));
    }
    unreachable!("the last try returns")
}

/// The host's refusal of an operation it does not have, said for the user.
fn unavailable(why: &str) -> String {
    if why.contains("not exposed to plugins") {
        "Reading Tidal needs a newer version of Chilpa.".into()
    } else {
        why.into()
    }
}

/// How long the service asked to wait, from its 429 body (`retryAfter`, in
/// seconds); ten seconds when it did not say.
fn retry_after(body: &str) -> Duration {
    let seconds = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|b| b["retryAfter"].as_u64())
        .unwrap_or(10);
    Duration::from_secs(seconds.clamp(1, LONGEST_WAIT_S))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_is_the_one_the_service_asked_for_within_a_minute() {
        assert_eq!(retry_after(r#"{"error":"Rate limit exceeded","retryAfter":17}"#), Duration::from_secs(17));
        assert_eq!(retry_after(r#"{"retryAfter":0}"#), Duration::from_secs(1));
        assert_eq!(retry_after(r#"{"retryAfter":3600}"#), Duration::from_secs(60));
        assert_eq!(retry_after("not json"), Duration::from_secs(10));
    }

    #[test]
    fn an_older_host_is_said_as_such() {
        assert_eq!(unavailable("This host operation is not exposed to plugins."), "Reading Tidal needs a newer version of Chilpa.");
        assert_eq!(unavailable("Chilpa disconnected."), "Chilpa disconnected.");
    }
}
