//! Official host-side CONTROL initialization, echo, system metrics, and capability payloads
//! required by port-mapping viewers (official UU Remote clients and uu_port_mapping).

use serde_json::{json, Value};

pub const ICE_FINISHED_EVENT: &str = "ice_finished_log";
pub const FORWARD_SETTING_EVENT: &str = "forward_setting";

fn varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 128 {
        out.push((value as u8 & 127) | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

fn integer(number: u32, value: i32, out: &mut Vec<u8>) {
    if value != 0 {
        varint(u64::from(number) << 3, out);
        varint(value as i64 as u64, out);
    }
}

fn boolean(number: u32, value: bool, out: &mut Vec<u8>) {
    if value {
        integer(number, 1, out);
    }
}

fn bytes(number: u32, value: &[u8], out: &mut Vec<u8>) {
    varint((u64::from(number) << 3) | 2, out);
    varint(value.len() as u64, out);
    out.extend_from_slice(value);
}

fn text(number: u32, value: &str, out: &mut Vec<u8>) {
    if !value.is_empty() {
        bytes(number, value.as_bytes(), out);
    }
}

/// Top-level `Message { 1 seq, 2 timestamp, <which> payload }`.
pub fn envelope(seq: u64, timestamp: u64, which: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if seq != 0 {
        out.push(8);
        varint(seq, &mut out);
    }
    if timestamp != 0 {
        out.push(16);
        varint(timestamp, &mut out);
    }
    bytes(which, payload, &mut out);
    out
}

/// Nominal 1920x1080 ScreenSources (Message field 7) for headless/port-mapping tool peers.
pub fn encode_nominal_screen_sources(seq: u64, timestamp: u64, display_name: &str) -> Vec<u8> {
    let mut rect = Vec::new();
    for (field, value) in [(3, 1920), (4, 1080), (5, 1920), (6, 1080)] {
        integer(field, value, &mut rect);
    }
    let mut screen = Vec::new();
    integer(2, 60, &mut screen); // fps = 60
    bytes(3, &rect, &mut screen); // resolution
    bytes(4, &rect, &mut screen); // current_resolution
    bytes(6, &rect, &mut screen); // init_resolution
    boolean(7, true, &mut screen); // primary
    screen.push(65); // field 8 Double dpr = 1.0
    screen.extend_from_slice(&1.0f64.to_le_bytes());
    text(10, display_name, &mut screen);
    let mut payload = Vec::new();
    bytes(1, &screen, &mut payload);
    envelope(seq, timestamp, 7, &payload)
}

/// Message field 8 CaptureChange (desktop=0, type_value=0).
pub fn encode_capture_change(seq: u64, timestamp: u64, description: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    text(3, description, &mut payload);
    envelope(seq, timestamp, 8, &payload)
}

/// Message field 13 SystemMetrics with Allow permissions (capture=2, operation=2, control=2).
/// Official port-mapping viewers require Allow here and abort on Reject.
pub fn encode_system_metrics_allow(seq: u64, timestamp: u64) -> Vec<u8> {
    let setting = [8u8 << 3, 2, 9 << 3, 2, 10 << 3, 2];
    let mut payload = vec![10, 2, 1, 2, 26, 0, 34];
    varint(setting.len() as u64, &mut payload);
    payload.extend_from_slice(&setting);
    envelope(seq, timestamp, 13, &payload)
}

/// Message field 15 SystemStateChange.field1 SecureDesktopState (unlocked).
pub fn encode_secure_desktop_unlocked(seq: u64, timestamp: u64) -> Vec<u8> {
    let mut change = Vec::new();
    bytes(1, &[], &mut change);
    envelope(seq, timestamp, 15, &change)
}

/// Verified SimpleAction echoResponse (Message field 3) correlating `request_seq`.
pub fn encode_echo_response(seq: u64, timestamp: u64, request_seq: u64) -> Vec<u8> {
    let args = format!(r#"{{"seq":{request_seq}}}"#);
    let mut action = vec![8, 1, 18];
    varint(args.len() as u64, &mut action);
    action.extend_from_slice(args.as_bytes());
    // FeatureFlag: 1 ff_capture_setting=4, 2 ff_simple_action=2, 3 ff_system_metrics=2, 6 ff_file_transfer_ftp=2.
    let flags = [8u8, 4, 16, 2, 24, 2, 48, 2];
    action.push(34);
    action.push(flags.len() as u8);
    action.extend_from_slice(&flags);
    envelope(seq, timestamp, 3, &action)
}

pub fn ice_finished(ice_id: &str, app_control_id: &str) -> Value {
    json!({"ice_id": ice_id, "app_control_id": app_control_id})
}

pub fn device_capability(client_id: &str, ice_id: &str) -> Value {
    json!({
        "client_id": client_id,
        "data": {
            "device_capability": {
                "display_info": [{"id": 0, "fps": 60, "type": 0, "hdr": -1}],
                "video_codec_capability": [{
                    "video_codec": 1,
                    "chroma_sampling": 1,
                    "codec_impl": 5,
                    "bit_depth": 8,
                    "width": 1920,
                    "height": 1080
                }],
                "ice_id": ice_id
            },
            "type": "device_capability"
        }
    })
}

pub fn sender_para_info(client_id: &str, ice_id: &str) -> Value {
    json!({
        "client_id": client_id,
        "data": {
            "sender_para_info": {
                "capture_impl": "Headless",
                "encoder_impl": "Software",
                "ice_id": ice_id,
                "sender_media_infos": [{"capture_impl": "Headless", "encoder_impl": "Software", "video_track_index": 0}],
                "video_track_index": 0
            },
            "type": "sender_para_info"
        }
    })
}
