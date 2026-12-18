//! Offline end-to-end harness for one audio job (gateway/dev/harness/run.sh).
//!
//! Four roles, each its own process:
//! - `relay`: a mock of relay/server.ts (register, discover, and the
//!   targeted relayOpen/relayReady/relayData/relayClose forwarding).
//! - `mac`: a mock Mac receiver. It registers with `audioCapabilities`,
//!   answers relayOpen, completes the Noise handshake as the responder with
//!   the same node/src/pin/noise.rs the gateway uses, says audioHello, and
//!   answers one audioRequest with a synthetic audioResult describing the PCM
//!   it received (sample count, duration, RMS, sha256). No model runs.
//! - `job`: the gateway side. It runs the gateway library's own relay client,
//!   registry, scheduler and `AudioDispatcher`, exactly as the binary wires
//!   them, and sends one window of 16 kHz mono s16le PCM.
//! - `keygen`: a random X25519 key pair, as hex.
//!
//! Nothing here reaches a real relay, Mac or box; run.sh runs every role on
//! 127.0.0.1 inside a container started with `--network none`.
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use clap::{Parser, Subcommand};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use teale_gateway::audio::{AudioDispatcher, AuthorizedWindow};
use teale_gateway::{
    config::Config, identity::GatewayIdentity, registry::Registry, relay_client,
    scheduler::Scheduler,
};
use teale_protocol::audio::{Frame, Language, MAX_REQUEST, MODEL, TASK};
use teale_protocol::{HardwareCapability, NodeCapabilities};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use x25519_dalek::{PublicKey, StaticSecret};

#[allow(dead_code)]
#[path = "../../node/src/pin/noise.rs"]
mod noise;

#[derive(Parser)]
#[command(about = "Offline audio harness: mock relay, mock Mac, one gateway job")]
struct Args {
    #[command(subcommand)]
    role: Role,
}

#[derive(Subcommand)]
enum Role {
    /// Print a random X25519 key pair: `<secret hex> <public hex>`.
    Keygen,
    /// Mock relay (relay/server.ts semantics) on ws://LISTEN/ws.
    Relay {
        #[arg(long, default_value = "127.0.0.1:18081")]
        listen: String,
    },
    /// Mock Mac audio receiver.
    Mac {
        #[arg(long)]
        relay: String,
        #[arg(long)]
        node_id: String,
        /// The Mac's X25519 secret (hex).
        #[arg(long)]
        wg_secret: String,
        /// The gateway's X25519 public key (hex), the pin the Mac checks.
        #[arg(long)]
        gateway_wg_public: String,
    },
    /// One audio job through the gateway's relay client and AudioDispatcher.
    Job {
        #[arg(long)]
        config: String,
        #[arg(long)]
        mac_node_id: String,
        /// The Mac's X25519 public key (hex), as the operator pins it.
        #[arg(long)]
        mac_wg_public: String,
        /// The gateway's X25519 secret (hex).
        #[arg(long)]
        gateway_wg_secret: String,
        /// Raw 16 kHz mono s16le PCM.
        #[arg(long)]
        pcm: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    match Args::parse().role {
        Role::Keygen => {
            let secret = StaticSecret::from(rand::random::<[u8; 32]>());
            let public = PublicKey::from(&secret);
            println!(
                "{} {}",
                hex::encode(secret.to_bytes()),
                hex::encode(public.as_bytes())
            );
            Ok(())
        }
        Role::Relay { listen } => relay(&listen).await,
        Role::Mac {
            relay,
            node_id,
            wg_secret,
            gateway_wg_public,
        } => {
            mac(
                &relay,
                &node_id,
                key32(&wg_secret)?,
                key32(&gateway_wg_public)?,
            )
            .await
        }
        Role::Job {
            config,
            mac_node_id,
            mac_wg_public,
            gateway_wg_secret,
            pcm,
        } => {
            job(
                &config,
                &mac_node_id,
                key32(&mac_wg_public)?,
                key32(&gateway_wg_secret)?,
                &pcm,
            )
            .await
        }
    }
}

fn key32(hex_key: &str) -> Result<[u8; 32]> {
    hex::decode(hex_key.trim())?
        .try_into()
        .map_err(|_| anyhow!("a key is 32 bytes of hex"))
}

fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0 * 10.0).round() / 10.0
}

// ---------------------------------------------------------------- relay ---

struct Peer {
    conn: u64,
    tx: mpsc::UnboundedSender<Message>,
    info: Value,
}

type Peers = Arc<Mutex<HashMap<String, Peer>>>;

/// Seconds since 2001-01-01 (Swift's reference date), as relay/server.ts.
fn now_reference_seconds() -> f64 {
    let unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    unix - 978_307_200.0
}

async fn relay(listen: &str) -> Result<()> {
    let listener = TcpListener::bind(listen)
        .await
        .with_context(|| format!("bind {listen}"))?;
    println!("[relay] listening on ws://{listen}/ws");
    let peers: Peers = Arc::default();
    let mut next_conn = 0u64;
    loop {
        let (stream, _) = listener.accept().await?;
        next_conn += 1;
        let peers = peers.clone();
        let conn = next_conn;
        tokio::spawn(async move {
            if let Err(e) = relay_connection(stream, conn, peers).await {
                println!("[relay] connection {conn}: {e}");
            }
        });
    }
}

fn short(id: &str) -> &str {
    &id[..id.len().min(12)]
}

async fn relay_connection(stream: TcpStream, conn: u64, peers: Peers) -> Result<()> {
    let ws = tokio_tungstenite::accept_async(stream).await?;
    let (mut write, mut read) = ws.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let writer = tokio::spawn(async move {
        while let Some(m) = rx.recv().await {
            if write.send(m).await.is_err() {
                break;
            }
        }
    });
    let mut node: Option<String> = None;
    while let Some(message) = read.next().await {
        // A disconnected socket must also run the peerLeft cleanup below.
        let Ok(message) = message else { break };
        let text = match message {
            Message::Text(t) => t.to_string(),
            Message::Binary(b) => String::from_utf8_lossy(&b).into_owned(),
            Message::Close(_) => break,
            _ => continue,
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) else {
            let _ = tx.send(error("invalid_json", "Could not decode relay message"));
            continue;
        };
        let Some((kind, raw)) = map.into_iter().next() else {
            continue;
        };
        let payload = raw.get("_0").cloned().unwrap_or(raw);
        let from = node.as_deref().unwrap_or("unregistered");
        println!(
            "[relay] {kind:<17} from {:<12} {} bytes",
            short(from),
            text.len()
        );
        match kind.as_str() {
            "register" => {
                let Some(id) = payload
                    .get("nodeID")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    let _ = tx.send(error(
                        "invalid_register",
                        "Missing nodeID in register payload",
                    ));
                    continue;
                };
                let now = now_reference_seconds();
                let info = json!({
                    "nodeID": id, "publicKey": payload.get("publicKey"),
                    "wgPublicKey": payload.get("wgPublicKey").cloned().unwrap_or(Value::Null),
                    "displayName": payload.get("displayName"),
                    "capabilities": payload.get("capabilities"),
                    "natType": "unknown", "endpoints": [],
                });
                let refresh = {
                    let mut peers = peers.lock().unwrap();
                    let refresh = peers.get(&id).is_some_and(|p| p.conn == conn);
                    peers.insert(
                        id.clone(),
                        Peer {
                            conn,
                            tx: tx.clone(),
                            info,
                        },
                    );
                    refresh
                };
                node = Some(id.clone());
                let _ = tx.send(text_message(&json!({"registerAck":
                    {"nodeID": id, "registeredAt": now, "ttlSeconds": 300}})));
                if !refresh {
                    let joined = json!({"peerJoined": {"nodeID": id, "displayName": payload.get("displayName")}});
                    for (other, peer) in peers.lock().unwrap().iter() {
                        if *other != id {
                            let _ = peer.tx.send(text_message(&joined));
                        }
                    }
                }
            }
            "discover" => {
                let asking = payload
                    .get("requestingNodeID")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let now = now_reference_seconds();
                let list: Vec<Value> = peers
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(id, _)| id.as_str() != asking)
                    .map(|(_, p)| {
                        let mut info = p.info.clone();
                        info["lastSeen"] = json!(now);
                        info
                    })
                    .collect();
                let _ = tx.send(text_message(&json!({"discoverResponse": {"peers": list}})));
            }
            "offer" | "answer" | "iceCandidate" | "relayOpen" | "relayReady" | "relayData"
            | "relayClose" => {
                let to = payload
                    .get("toNodeID")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let target = peers.lock().unwrap().get(&to).map(|p| p.tx.clone());
                match target {
                    Some(target) => {
                        let mut wrapped = serde_json::Map::new();
                        wrapped.insert(kind.clone(), payload);
                        let _ = target.send(text_message(&Value::Object(wrapped)));
                    }
                    None => {
                        let _ = tx.send(error(
                            "peer_not_found",
                            &format!("Peer {to} is not connected"),
                        ));
                    }
                }
            }
            other => {
                let _ = tx.send(error(
                    "unsupported_message",
                    &format!("Unsupported relay message: {other}"),
                ));
            }
        }
    }
    if let Some(id) = node {
        let left = {
            let mut peers = peers.lock().unwrap();
            if peers.get(&id).is_some_and(|p| p.conn == conn) {
                peers.remove(&id);
                true
            } else {
                false
            }
        };
        if left {
            let message = json!({"peerLeft": {"nodeID": id, "displayName": ""}});
            for peer in peers.lock().unwrap().values() {
                let _ = peer.tx.send(text_message(&message));
            }
            println!("[relay] {} left", short(&id));
        }
    }
    writer.abort();
    Ok(())
}

fn text_message(v: &Value) -> Message {
    Message::Text(v.to_string())
}

fn error(code: &str, message: &str) -> Message {
    text_message(&json!({"error": {"code": code, "message": message}}))
}

// ------------------------------------------------------------------ mac ---

fn mac_capabilities() -> Result<Value> {
    let caps = NodeCapabilities {
        hardware: HardwareCapability {
            chip_family: "m3".to_string(),
            chip_name: "Apple M3 Ultra (mock)".to_string(),
            total_ram_gb: 96.0,
            gpu_core_count: 60,
            memory_bandwidth_gbs: 800.0,
            tier: 1,
            gpu_backend: Some("metal".to_string()),
            platform: Some("macOS".to_string()),
            gpu_vram_gb: None,
        },
        loaded_models: Vec::new(),
        max_model_size_gb: 0.0,
        is_available: true,
        ptn_ids: None,
        swappable_models: Vec::new(),
        max_concurrent_requests: Some(1),
        effective_context: None,
        on_ac_power: Some(true),
        backend_slots_busy: None,
        backend_slots_total: None,
    };
    let mut value = serde_json::to_value(caps)?;
    // What the Mac lists under `audioCapabilities` (never `loadedModels`).
    value["audioCapabilities"] =
        json!([{"capability": TASK, "model": MODEL, "languages": ["pt", "en"]}]);
    Ok(value)
}

struct MacSession {
    cipher: Option<noise::NoiseSession>,
    opened: Instant,
}

async fn mac(
    relay_url: &str,
    node_id: &str,
    wg_secret: [u8; 32],
    gateway_pin: [u8; 32],
) -> Result<()> {
    let secret = StaticSecret::from(wg_secret);
    let wg_public = hex::encode(PublicKey::from(&secret).as_bytes());
    let gateway_pin = PublicKey::from(gateway_pin);
    let url = format!("{relay_url}?node={node_id}");
    let (ws, _) = tokio_tungstenite::connect_async(&url)
        .await
        .with_context(|| format!("connect {url}"))?;
    let (mut write, mut read) = ws.split();
    let register = json!({"register": {"_0": {
        "nodeID": node_id, "publicKey": node_id, "wgPublicKey": wg_public,
        "displayName": "Mock Mac (harness)", "capabilities": mac_capabilities()?,
        "signature": "",
    }}});
    write.send(text_message(&register)).await?;
    let mut sessions: HashMap<String, MacSession> = HashMap::new();
    // Faults are confined to the simulated receiver, after it authenticated
    // the request and before its single encrypted result reaches the relay.
    let control = std::env::var_os("MOCK_AUDIO_CONTROL");
    let mut previous = String::new();
    while let Some(message) = read.next().await {
        let text = match message? {
            Message::Text(t) => t.to_string(),
            Message::Close(_) => break,
            _ => continue,
        };
        let value: Value = serde_json::from_str(&text)?;
        let Some((kind, payload)) = value.as_object().and_then(|m| m.iter().next()) else {
            continue;
        };
        match kind.as_str() {
            "registerAck" => println!("[mac] registered as {}", short(node_id)),
            "relayOpen" => {
                let from = payload["fromNodeID"].as_str().unwrap_or_default();
                let session = payload["sessionID"].as_str().unwrap_or_default();
                println!(
                    "[mac] relayOpen from {} session {}",
                    short(from),
                    short(session)
                );
                sessions.insert(
                    session.to_owned(),
                    MacSession {
                        cipher: None,
                        opened: Instant::now(),
                    },
                );
                let ready = json!({"relayReady": {"_0": {"fromNodeID": node_id, "toNodeID": from, "sessionID": session}}});
                write.send(text_message(&ready)).await?;
            }
            "relayData" => {
                let from = payload["fromNodeID"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                let session_id = payload["sessionID"].as_str().unwrap_or_default().to_owned();
                let Some(session) = sessions.get_mut(&session_id) else {
                    println!("[mac] relayData on an unknown session; ignored");
                    continue;
                };
                let bytes = STANDARD.decode(payload["data"].as_str().unwrap_or_default())?;
                let replies = mac_packet(session, &secret, &gateway_pin, &bytes)?;
                if let Some(path) = control.as_ref().filter(|_| replies.len() == 1) {
                    let mode = std::fs::read_to_string(path)?;
                    match mode.trim() {
                        "hold" => {
                            println!("[mac] holding result");
                            while std::fs::read_to_string(path)?.trim() == "hold" {
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                        }
                        "stall" => {
                            println!("[mac] withholding result");
                            continue;
                        }
                        "drop-second" if previous == mode => {
                            println!("[mac] disconnecting during second window");
                            return Ok(());
                        }
                        "drop-second" | "normal" => {}
                        _ => bail!("unknown mock audio control"),
                    }
                    previous = mode;
                }
                for reply in replies {
                    let data = json!({"relayData": {"_0": {"fromNodeID": node_id, "toNodeID": from,
                        "sessionID": session_id, "data": STANDARD.encode(reply)}}});
                    write.send(text_message(&data)).await?;
                }
            }
            "relayClose" => {
                let session = payload["sessionID"].as_str().unwrap_or_default();
                sessions.remove(session);
                println!("[mac] relayClose session {}", short(session));
            }
            "error" => println!("[mac] relay error: {payload}"),
            _ => {}
        }
    }
    Ok(())
}

/// One relayData packet on an audio session; returns the packets to send.
fn mac_packet(
    session: &mut MacSession,
    secret: &StaticSecret,
    gateway_pin: &PublicKey,
    bytes: &[u8],
) -> Result<Vec<Vec<u8>>> {
    let Some(cipher) = session.cipher.as_mut() else {
        // Handshake: 0x01 || msg1  ->  0x02 || msg2, then the encrypted hello.
        if bytes.first() != Some(&0x01) {
            bail!("expected a handshake packet");
        }
        let ephemeral = StaticSecret::from(rand::random::<[u8; 32]>());
        let (msg2, keys, initiator) =
            noise::responder_complete(secret, &bytes[1..], ephemeral, &noise::timestamp_payload())?;
        if initiator.as_bytes() != gateway_pin.as_bytes() {
            bail!("the initiator's static key is not the pinned gateway key");
        }
        let mut cipher = noise::NoiseSession::new(keys);
        let hello = Frame::AudioHello {
            capability: TASK.into(),
            model: MODEL.into(),
            languages: [Language::Pt, Language::En],
            max_cost: 0,
        }
        .encode()
        .map_err(|_| anyhow!("audioHello encode"))?;
        let mut handshake = vec![0x02];
        handshake.extend_from_slice(&msg2);
        let sealed_hello = cipher.encrypt(&hello);
        session.cipher = Some(cipher);
        println!("[mac] handshake done (initiator key = pinned gateway key); audioHello sent, {:.1} ms after relayOpen",
            ms(session.opened.elapsed()));
        return Ok(vec![handshake, sealed_hello]);
    };
    let plain = cipher.decrypt(bytes)?;
    match Frame::decode(&plain, MAX_REQUEST).map_err(|_| anyhow!("frame decode"))? {
        Frame::AudioRequest {
            request_id, pcm, ..
        } => {
            let received = Instant::now();
            let pcm = STANDARD.decode(pcm)?;
            let (pairs, _) = pcm.as_chunks::<2>();
            let samples: Vec<i16> = pairs.iter().copied().map(i16::from_le_bytes).collect();
            let energy: f64 = samples.iter().map(|s| f64::from(*s).powi(2)).sum();
            let rms = (energy / samples.len().max(1) as f64).sqrt() / 32768.0;
            let digest = hex::encode(Sha256::digest(&pcm));
            let text = format!(
                "mock transcript: {} samples = {:.3} s of 16 kHz mono s16le, rms {:.3}, pcm sha256 {}",
                samples.len(),
                samples.len() as f64 / 16_000.0,
                rms,
                digest
            );
            println!(
                "[mac] audioRequest {} with {} PCM bytes; replying audioResult",
                short(&request_id),
                pcm.len()
            );
            let reply = Frame::AudioResult {
                request_id,
                text,
                language: Language::En,
            }
            .encode()
            .map_err(|_| anyhow!("audioResult encode"))?;
            let sealed = cipher.encrypt(&reply);
            println!("[mac] reply built in {:.1} ms", ms(received.elapsed()));
            Ok(vec![sealed])
        }
        Frame::AudioCancel { request_id } => {
            println!("[mac] audioCancel {}", short(&request_id));
            Ok(Vec::new())
        }
        _ => bail!("unexpected frame from the gateway"),
    }
}

// ------------------------------------------------------------------ job ---

async fn job(
    config_path: &str,
    mac_node_id: &str,
    mac_wg_public: [u8; 32],
    gateway_wg_secret: [u8; 32],
    pcm_path: &str,
) -> Result<()> {
    let started = Instant::now();
    teale_gateway::metrics::init();
    let config = Config::load(config_path)?;
    let identity = Arc::new(GatewayIdentity::load_or_create(&config.identity_path)?);
    let registry = Registry::new(config.reliability.clone());
    let scheduler = Scheduler::new(config.scheduler.clone());
    let relay = relay_client::spawn(&config, identity.clone(), registry.clone()).await?;
    println!(
        "[gateway] node {} connecting to {}",
        short(&identity.node_id()),
        config.relay.url
    );

    // Discovery: the relay client's own periodic discover runs too; nudge it
    // so the harness need not wait for the cold-start poll.
    let discover_deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if registry
            .snapshot_devices()
            .iter()
            .any(|d| d.node_id == mac_node_id)
        {
            break;
        }
        if Instant::now() > discover_deadline {
            bail!("the mock Mac did not appear in the gateway registry within 20 s");
        }
        let _ = relay.request_discover();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let discovered = started.elapsed();
    println!(
        "[gateway] mock Mac {} discovered in the registry",
        short(mac_node_id)
    );

    let pcm = std::fs::read(pcm_path).with_context(|| format!("read {pcm_path}"))?;
    let pcm_sha = hex::encode(Sha256::digest(&pcm));
    let local = StaticSecret::from(gateway_wg_secret);
    let dispatcher = AudioDispatcher::new(
        &registry,
        &scheduler,
        &relay,
        mac_node_id,
        PublicKey::from(mac_wg_public),
        &local,
    )
    .map_err(|f| anyhow!("dispatcher: {f:?}"))?;
    let (_alive, lifetime) = watch::channel(());
    let window = AuthorizedWindow::from_admission(TASK, "teale/audio-auto", 0, &pcm, lifetime)
        .map_err(|f| anyhow!("admission: {f:?}"))?;
    println!(
        "[gateway] audio job: {} PCM bytes ({:.3} s), sha256 {}",
        pcm.len(),
        pcm.len() as f64 / 32_000.0,
        pcm_sha
    );
    let job_start = Instant::now();
    let result = dispatcher.transcribe(window).await;
    let job_time = job_start.elapsed();
    let summary = match &result {
        Ok(t) => json!({
            "ok": true,
            "text": t.text,
            "language": serde_json::to_value(t.language)?,
            "pcm_sha256_matches": t.text.ends_with(&pcm_sha),
        }),
        Err(f) => json!({"ok": false, "failure": serde_json::to_value(f)?}),
    };
    let report = json!({
        "result": summary,
        "pcm_bytes": pcm.len(),
        "pcm_sha256": pcm_sha,
        "timings_ms": {
            "connect_and_discover": ms(discovered),
            "transcribe_job": ms(job_time),
            "process_total": ms(started.elapsed()),
        },
    });
    println!("RESULT {}", serde_json::to_string_pretty(&report)?);
    match result {
        Ok(t) if t.text.ends_with(&pcm_sha) => Ok(()),
        Ok(_) => bail!("the mock Mac's transcript does not name the PCM the gateway sent"),
        Err(f) => bail!("audio job failed: {f:?}"),
    }
}
