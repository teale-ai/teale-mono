use axum::{extract::State, Extension, Json};
use serde_json::{json, Value};

use crate::handlers::audio_relay::AudioStatus;
use crate::state::AppState;

pub async fn health(
    State(state): State<AppState>,
    audio: Option<Extension<AudioStatus>>,
) -> Json<Value> {
    let devices = state.registry.device_count();
    let audio = audio.is_some_and(|Extension(status)| status.on());
    Json(json!({
        "status": if devices > 0 { "ok" } else { "degraded" },
        "devices_connected": devices,
        "gateway_node_id": state.relay.node_id(),
        "audio": if audio { "on" } else { "off" },
    }))
}
