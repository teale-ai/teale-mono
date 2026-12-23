//! `[relay] allowed_senders`: which relay peers this node takes work from.
//!
//! The relay does not check that a message's `fromNodeID` belongs to the
//! socket that sent it (#252), so by default any peer that knows this
//! node's id can open a session and send it cluster messages. With the key
//! set, the node answers a session open, and acts on a cluster message or
//! a session close, only when the sender is listed. Everything else is
//! dropped with no reply: a reply to a forged sender would only reach a
//! third party.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tracing::warn;

use teale_protocol::{decode_relay_data, RelayDataPayload, RelaySessionPayload};

use crate::config::RelayConfig;

/// At most one refusal line per sender in this interval.
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Senders tracked by the refusal-line throttle; refusals from further
/// senders inside one interval are counted, not logged one by one.
const REFUSAL_LOG_SENDERS: usize = 256;

/// The sender rules read from `[relay]`.
#[derive(Debug, Clone)]
pub struct SenderPolicy {
    allowed: HashSet<String>,
}

impl SenderPolicy {
    /// `Ok(None)` when `allowed_senders` is not set: every sender is served.
    /// An entry that is not a node id is an error that names it.
    pub fn from_config(relay: &RelayConfig) -> anyhow::Result<Option<Self>> {
        let Some(list) = relay.allowed_senders.as_ref() else {
            return Ok(None);
        };
        if list.is_empty() {
            anyhow::bail!(
                "[relay] allowed_senders is empty: list the node ids to take work from, or remove the key"
            );
        }
        let mut allowed = HashSet::new();
        for entry in list {
            if entry.len() != 64 || !entry.bytes().all(|b| b.is_ascii_hexdigit()) {
                anyhow::bail!(
                    "[relay] allowed_senders: {:?} is not a node id (64 hex characters)",
                    entry
                );
            }
            allowed.insert(entry.to_ascii_lowercase());
        }
        Ok(Some(Self { allowed }))
    }

    fn allows(&self, sender: &str) -> bool {
        sender.len() == 64 && self.allowed.contains(&sender.to_ascii_lowercase())
    }
}

/// Gate state that outlives one relay connection. Lives in
/// `NodeRuntimeState`.
#[derive(Default)]
pub struct GateMemory {
    inner: Mutex<Memory>,
}

#[derive(Default)]
struct Memory {
    /// Short sender id -> when its last refusal line was logged.
    last_warned: HashMap<String, Instant>,
    /// Refusals not logged because `last_warned` was full.
    unlogged: u64,
}

/// The sender check for one relay connection: `None` from `from_config`
/// when no key is set (today's behaviour).
#[derive(Clone)]
pub struct RelayGate {
    policy: Arc<SenderPolicy>,
    memory: Arc<GateMemory>,
}

impl RelayGate {
    pub fn from_config(
        relay: &RelayConfig,
        memory: &Arc<GateMemory>,
    ) -> anyhow::Result<Option<Self>> {
        Ok(SenderPolicy::from_config(relay)?.map(|policy| Self {
            policy: Arc::new(policy),
            memory: memory.clone(),
        }))
    }

    /// Should this `relayOpen` be answered with `relayReady`?
    pub fn admit_open(&self, open: &RelaySessionPayload) -> bool {
        if self.policy.allows(&open.from_node_id) {
            return true;
        }
        self.note_refusal(&open.from_node_id, || "relayOpen".to_string());
        false
    }

    /// May the cluster message in this `relayData` be acted on?
    pub fn admit_data(&self, data: &RelayDataPayload) -> bool {
        if self.policy.allows(&data.from_node_id) {
            return true;
        }
        self.note_refusal(&data.from_node_id, || {
            format!("relayData ({})", cluster_kind(&data.data))
        });
        false
    }

    /// May this `relayClose` end a session (and abort its request)?
    pub fn admit_close(&self, close: &RelaySessionPayload) -> bool {
        if self.policy.allows(&close.from_node_id) {
            return true;
        }
        self.note_refusal(&close.from_node_id, || "relayClose".to_string());
        false
    }

    /// One WARN per refused sender per minute at most: the sender's short
    /// id and the kind of message, never the payload.
    fn note_refusal(&self, sender: &str, kind: impl FnOnce() -> String) {
        let sender = printable(sender, 16);
        let now = Instant::now();
        let unlogged = {
            let mut memory = self.memory.inner.lock().unwrap();
            memory
                .last_warned
                .retain(|_, at| now.duration_since(*at) < REFUSAL_LOG_INTERVAL);
            if memory.last_warned.contains_key(&sender) {
                return;
            }
            if memory.last_warned.len() >= REFUSAL_LOG_SENDERS {
                memory.unlogged += 1;
                return;
            }
            memory.last_warned.insert(sender.clone(), now);
            std::mem::take(&mut memory.unlogged)
        };
        let more = if unlogged > 0 {
            format!(" ({unlogged} refusal(s) from other senders not logged)")
        } else {
            String::new()
        };
        warn!(
            "Refused {} from {}: sender not in [relay] allowed_senders{}",
            kind(),
            sender,
            more
        );
    }
}

/// The cluster message type in a `relayData` (its only key), for the
/// refusal line; never any of its content.
fn cluster_kind(data: &serde_json::Value) -> String {
    decode_relay_data(data)
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|v| v.as_object()?.keys().next().cloned())
        .map(|kind| printable(&kind, 32))
        .unwrap_or_else(|| "undecodable".to_string())
}

/// Sender-controlled text for a log line: ASCII letters, digits and `_`
/// only, at most `max` of them.
fn printable(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(max)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::SenderPolicy;
    use crate::config::RelayConfig;

    fn relay(allowed: Option<Vec<&str>>) -> RelayConfig {
        RelayConfig {
            url: "ws://127.0.0.1:9/ws".to_string(),
            allowed_senders: allowed.map(|list| list.into_iter().map(String::from).collect()),
        }
    }

    #[test]
    fn allowed_senders_entries_are_checked_and_compared_without_case() {
        assert!(SenderPolicy::from_config(&relay(None)).unwrap().is_none());

        let upper = "AB".repeat(32);
        let policy = SenderPolicy::from_config(&relay(Some(vec![&upper])))
            .unwrap()
            .unwrap();
        assert!(policy.allows(&"ab".repeat(32)));
        assert!(policy.allows(&upper));
        assert!(!policy.allows(&"cd".repeat(32)));

        for bad in ["ab", &"zz".repeat(32), &format!("{} ", "ab".repeat(32))] {
            let err = SenderPolicy::from_config(&relay(Some(vec![&upper, bad])))
                .unwrap_err()
                .to_string();
            assert!(err.contains(&format!("{bad:?}")), "{err}");
        }
        let err = SenderPolicy::from_config(&relay(Some(vec![])))
            .unwrap_err()
            .to_string();
        assert!(err.contains("allowed_senders is empty"), "{err}");
    }
}
