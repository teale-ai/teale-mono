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

use teale_protocol::{
    decode_relay_data, verify_relay_open, RelayDataPayload, RelayOpenProof, RelaySessionPayload,
};

use crate::config::RelayConfig;

/// At most one refusal line per sender in this interval.
const REFUSAL_LOG_INTERVAL: Duration = Duration::from_secs(60);
/// Senders tracked by the refusal-line throttle; refusals from further
/// senders inside one interval are counted, not logged one by one.
const REFUSAL_LOG_SENDERS: usize = 256;
/// `require_signed_open`: the most a signed open's timestamp may differ
/// from this node's clock.
pub const OPEN_CLOCK_WINDOW_SECONDS: u64 = 300;
/// Proven opens remembered for the replay check. Only an open with a valid
/// signature by a listed sender is remembered, and only while its
/// timestamp is inside the window; when full, further opens are refused.
const MAX_SEEN_OPENS: usize = 16_384;
/// Proven sessions open at once; when full, further opens are refused.
const MAX_PROVEN_SESSIONS: usize = 4_096;

const NOT_LISTED: &str = "sender not in [relay] allowed_senders";

/// The sender rules read from `[relay]`.
#[derive(Debug, Clone)]
pub struct SenderPolicy {
    allowed: HashSet<String>,
    require_signed_open: bool,
}

impl SenderPolicy {
    /// `Ok(None)` when `allowed_senders` is not set: every sender is served.
    /// An entry that is not a node id is an error that names it.
    pub fn from_config(relay: &RelayConfig) -> anyhow::Result<Option<Self>> {
        let Some(list) = relay.allowed_senders.as_ref() else {
            if relay.require_signed_open {
                anyhow::bail!(
                    "[relay] require_signed_open = true needs allowed_senders: list the node ids whose signed opens to accept"
                );
            }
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
        Ok(Some(Self {
            allowed,
            require_signed_open: relay.require_signed_open,
        }))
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
    /// `require_signed_open`: session id -> the timestamp of its proven
    /// open. An entry leaves once that timestamp is more than the window in
    /// the past; a replay after that fails the clock check instead.
    seen_opens: HashMap<String, i64>,
    /// `require_signed_open`: proven sessions that are still open.
    proven: HashMap<String, Proven>,
}

struct Proven {
    /// The sender that opened the session (lower case).
    sender: String,
    opened: Instant,
    /// Requests running on the session; an idle proven session is dropped
    /// once it is older than the window.
    requests: usize,
}

/// The sender check for one relay connection: `None` from `from_config`
/// when no key is set (today's behaviour).
#[derive(Clone)]
pub struct RelayGate {
    policy: Arc<SenderPolicy>,
    memory: Arc<GateMemory>,
    /// This node's id: the `toNodeID` a signed open must have been signed for.
    node_id: String,
}

impl RelayGate {
    pub fn from_config(
        relay: &RelayConfig,
        memory: &Arc<GateMemory>,
        node_id: &str,
    ) -> anyhow::Result<Option<Self>> {
        Ok(SenderPolicy::from_config(relay)?.map(|policy| Self {
            policy: Arc::new(policy),
            memory: memory.clone(),
            node_id: node_id.to_string(),
        }))
    }

    /// Should this `relayOpen` (`raw`: the relay message it came in) be
    /// answered with `relayReady`? With `require_signed_open`, a yes also
    /// makes the session proven.
    pub fn admit_open(&self, open: &RelaySessionPayload, raw: &str) -> bool {
        match self.check_open(open, raw) {
            Ok(()) => true,
            Err(reason) => {
                self.note_refusal(&open.from_node_id, || "relayOpen".to_string(), &reason);
                false
            }
        }
    }

    fn check_open(&self, open: &RelaySessionPayload, raw: &str) -> Result<(), String> {
        if !self.policy.allows(&open.from_node_id) {
            return Err(NOT_LISTED.to_string());
        }
        if !self.policy.require_signed_open {
            return Ok(());
        }
        let proof = RelayOpenProof::from_message(raw);
        let (Some(timestamp), Some(signature)) = (proof.timestamp, proof.signature) else {
            return Err("no signature (require_signed_open)".to_string());
        };
        // The signature is checked first, so that a clock line is only
        // ever printed for an open the sender really signed.
        if !verify_relay_open(
            &open.from_node_id,
            &self.node_id,
            &open.session_id,
            timestamp,
            &signature,
        ) {
            return Err("bad signature".to_string());
        }
        let now = unix_now();
        let skew = now.abs_diff(timestamp);
        if skew > OPEN_CLOCK_WINDOW_SECONDS {
            return Err(format!(
                "the clocks differ by {skew} seconds (at most {OPEN_CLOCK_WINDOW_SECONDS} allowed); check this machine's clock"
            ));
        }
        let mut memory = self.memory.inner.lock().unwrap();
        let window = OPEN_CLOCK_WINDOW_SECONDS as i64;
        memory
            .seen_opens
            .retain(|_, seen| seen.saturating_add(window) >= now);
        if memory.seen_opens.contains_key(&open.session_id) {
            return Err("session seen before".to_string());
        }
        if memory.seen_opens.len() >= MAX_SEEN_OPENS {
            return Err(format!(
                "more than {MAX_SEEN_OPENS} sessions opened within {OPEN_CLOCK_WINDOW_SECONDS} seconds"
            ));
        }
        let idle_limit = Duration::from_secs(OPEN_CLOCK_WINDOW_SECONDS);
        memory
            .proven
            .retain(|_, p| p.requests > 0 || p.opened.elapsed() < idle_limit);
        if memory.proven.len() >= MAX_PROVEN_SESSIONS {
            return Err(format!("more than {MAX_PROVEN_SESSIONS} sessions open"));
        }
        memory.seen_opens.insert(open.session_id.clone(), timestamp);
        memory.proven.insert(
            open.session_id.clone(),
            Proven {
                sender: open.from_node_id.to_ascii_lowercase(),
                opened: Instant::now(),
                requests: 0,
            },
        );
        Ok(())
    }

    /// May the cluster message in this `relayData` be acted on? With
    /// `require_signed_open`, only on a proven session, from its opener.
    pub fn admit_data(&self, data: &RelayDataPayload) -> bool {
        let refused = if !self.policy.allows(&data.from_node_id) {
            NOT_LISTED
        } else if !self.policy.require_signed_open
            || self.opened_by(&data.session_id, &data.from_node_id)
        {
            return true;
        } else {
            "session not opened by this sender with a valid signature"
        };
        self.note_refusal(
            &data.from_node_id,
            || format!("relayData ({})", cluster_kind(&data.data)),
            refused,
        );
        false
    }

    /// May this `relayClose` end a session (and abort its request)? With
    /// `require_signed_open`, only its opener can, and the session is
    /// forgotten; a close for a session already gone is ignored quietly.
    pub fn admit_close(&self, close: &RelaySessionPayload) -> bool {
        if !self.policy.allows(&close.from_node_id) {
            self.note_refusal(&close.from_node_id, || "relayClose".to_string(), NOT_LISTED);
            return false;
        }
        if !self.policy.require_signed_open {
            return true;
        }
        let mut memory = self.memory.inner.lock().unwrap();
        let opener = memory
            .proven
            .get(&close.session_id)
            .map(|p| p.sender.clone());
        match opener {
            Some(sender) if sender == close.from_node_id.to_ascii_lowercase() => {
                memory.proven.remove(&close.session_id);
                true
            }
            Some(_) => {
                drop(memory);
                self.note_refusal(
                    &close.from_node_id,
                    || "relayClose".to_string(),
                    "session opened by another sender",
                );
                false
            }
            None => false,
        }
    }

    /// An inference request starts on `session`: with `require_signed_open`
    /// the returned guard forgets the session when the request ends, on
    /// every path (its worker task is dropped when aborted).
    pub fn request_started(&self, session: &str) -> Option<RequestEnd> {
        if !self.policy.require_signed_open {
            return None;
        }
        if let Some(p) = self.memory.inner.lock().unwrap().proven.get_mut(session) {
            p.requests += 1;
        }
        Some(RequestEnd {
            memory: self.memory.clone(),
            session: session.to_string(),
        })
    }

    fn opened_by(&self, session: &str, sender: &str) -> bool {
        let memory = self.memory.inner.lock().unwrap();
        memory
            .proven
            .get(session)
            .is_some_and(|p| p.sender == sender.to_ascii_lowercase())
    }

    /// One WARN per refused sender per minute at most: the sender's short
    /// id, the kind of message and the reason, never the payload.
    fn note_refusal(&self, sender: &str, kind: impl FnOnce() -> String, reason: &str) {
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
        warn!("Refused {} from {}: {}{}", kind(), sender, reason, more);
    }
}

/// Forgets a proven session when the request on it ends.
pub struct RequestEnd {
    memory: Arc<GateMemory>,
    session: String,
}

impl Drop for RequestEnd {
    fn drop(&mut self) {
        if let Ok(mut memory) = self.memory.inner.lock() {
            memory.proven.remove(&self.session);
        }
    }
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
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
            require_signed_open: false,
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

        let mut signed_alone = relay(None);
        signed_alone.require_signed_open = true;
        let err = SenderPolicy::from_config(&signed_alone)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("require_signed_open = true needs allowed_senders"),
            "{err}"
        );
    }
}
