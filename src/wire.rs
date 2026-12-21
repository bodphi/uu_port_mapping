use crate::protocol::{decode_wire, WireValue};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const CHANNELS: [&str; 5] = [
    "CONTROL_DATA_CHANNEL",
    "TEXT_DATA_CHANNEL",
    "STREAMER_DATA_CHANNEL",
    "FILE_DATA_CHANNEL",
    "BINARY_DATA_CHANNEL",
];

pub fn uuid() -> String {
    let mut b: [u8; 16] = rand::random();
    b[6] = (b[6] & 15) | 64;
    b[8] = (b[8] & 63) | 128;
    let s = hex::encode(b);
    format!("{}-{}-{}-{}-{}", &s[..8], &s[8..12], &s[12..16], &s[16..20], &s[20..])
}

pub fn varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
}

pub fn int(field: u32, value: u64, out: &mut Vec<u8>) {
    varint(u64::from(field) << 3, out);
    varint(value, out);
}

pub fn bytes(field: u32, value: &[u8], out: &mut Vec<u8>) {
    varint((u64::from(field) << 3) | 2, out);
    varint(value.len() as u64, out);
    out.extend(value);
}

pub fn envelope(seq: u64, kind: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    int(1, seq, &mut out);
    bytes(kind, payload, &mut out);
    out
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Display {
    pub id: u32,
    pub fps: u32,
    pub r#type: u32,
    pub hdr: u32,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Codec {
    pub video_codec: u32,
    pub chroma_sampling: u32,
    pub codec_impl: u32,
    pub bit_depth: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Deserialize)]
pub struct Shape {
    pub capture_type: u32,
    pub platform: u32,
    pub client_version: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub chroma: u32,
    #[serde(default)]
    pub displays: Vec<Display>,
    #[serde(default)]
    pub codecs: Vec<Codec>,
}

impl Shape {
    /// Minimal shape for a port-mapping peer (`capture_type = 9`).
    pub fn portmap() -> Self {
        Self {
            capture_type: 9,
            platform: 3,
            client_version: "4.42.0".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            chroma: 1,
            displays: Vec::new(),
            codecs: Vec::new(),
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if ![1, 5, 8, 9].contains(&self.capture_type)
            || ![3, 4].contains(&self.platform)
            || self.width == 0
            || self.height == 0
            || self.fps == 0
            || ![1, 3].contains(&self.chroma)
        {
            return Err("Invalid viewer shape".into());
        }
        Ok(())
    }

    pub fn connect_options(&self, device: &str) -> Result<Vec<u8>, String> {
        self.validate()?;
        let mut out = Vec::new();
        int(1, self.capture_type.into(), &mut out);
        int(8, self.platform.into(), &mut out);
        bytes(9, device.as_bytes(), &mut out);
        int(10, 1, &mut out);
        if self.capture_type != 5 {
            bytes(12, self.client_version.as_bytes(), &mut out);
        }
        Ok(out)
    }

    pub fn control(&self, id: &str) -> Result<Value, String> {
        self.validate()?;
        let streamer = json!({
            "control_id": id,
            "device_capability": {
                "display_info": self.displays,
                "ice_id": "",
                "video_codec_capability": self.codecs
            }
        });
        Ok(json!({
            "app_control_id": id,
            "app_data": { "_placeholder": true, "num": 0 },
            "streamer_data": streamer.to_string()
        }))
    }
}

const VIEWER_FEATURES: [[u32; 2]; 7] = [[1, 6], [2, 2], [3, 1], [4, 2], [6, 2], [7, 2], [9, 1]];

fn feature_flag(flags: &[[u32; 2]]) -> Vec<u8> {
    let mut out = Vec::new();
    for [f, v] in flags {
        int(*f, (*v).into(), &mut out);
    }
    out
}

pub fn echo_request(seq: u64) -> Vec<u8> {
    let mut action = Vec::new();
    int(1, 0, &mut action);
    bytes(4, &feature_flag(&VIEWER_FEATURES), &mut action);
    envelope(seq, 3, &action)
}

pub fn echo_request_seq(data: &[u8]) -> Option<u64> {
    let fields = decode_wire(data).ok()?;
    let seq = fields.iter().find_map(|f| match (f.number, &f.value) {
        (1, WireValue::Varint(v)) => Some(*v),
        _ => None,
    })?;
    fields.iter().find_map(|f| match (f.number, &f.value) {
        (3, WireValue::Bytes(action)) => decode_wire(action)
            .ok()?
            .iter()
            .find_map(|f| match (f.number, &f.value) {
                (1, WireValue::Varint(v)) => Some(*v),
                _ => None,
            })
            .unwrap_or(0)
            .eq(&0)
            .then_some(seq),
        _ => None,
    })
}

pub fn echo_response(seq: u64, request_seq: u64) -> Vec<u8> {
    let mut action = Vec::new();
    int(1, 1, &mut action);
    bytes(2, format!("{{\"seq\":{request_seq}}}").as_bytes(), &mut action);
    bytes(4, &feature_flag(&VIEWER_FEATURES), &mut action);
    envelope(seq, 3, &action)
}

pub fn echo_matches(data: &[u8], seq: u64) -> bool {
    let Ok(fields) = decode_wire(data) else {
        return false;
    };
    fields.iter().any(|f| match (f.number, &f.value) {
        (3, WireValue::Bytes(action)) => {
            let Ok(fields) = decode_wire(action) else {
                return false;
            };
            let response = fields
                .iter()
                .any(|f| f.number == 1 && f.value == WireValue::Varint(1));
            response
                && fields.iter().any(|f| match (f.number, &f.value) {
                    (2, WireValue::Bytes(args)) => {
                        serde_json::from_slice::<Value>(args)
                            .ok()
                            .and_then(|v| v.get("seq").and_then(Value::as_u64))
                            == Some(seq)
                    }
                    _ => false,
                })
        }
        _ => false,
    })
}
