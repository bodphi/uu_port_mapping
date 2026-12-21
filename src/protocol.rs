//! Dependency-free protobuf wire inspection for the binary control/file channels.

#[derive(Debug, PartialEq, Eq)]
pub enum WireValue<'a> {
    Varint(u64),
    Fixed64([u8; 8]),
    Bytes(&'a [u8]),
    Fixed32([u8; 4]),
}

#[derive(Debug, PartialEq, Eq)]
pub struct WireField<'a> {
    pub number: u32,
    pub value: WireValue<'a>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum WireError {
    Truncated,
    VarintOverflow,
    InvalidField,
    UnsupportedWireType(u8),
}

fn varint(input: &[u8], offset: &mut usize) -> Result<u64, WireError> {
    let mut result = 0;
    for shift in (0..70).step_by(7) {
        let byte = *input.get(*offset).ok_or(WireError::Truncated)?;
        *offset += 1;
        if shift == 63 && byte > 1 {
            return Err(WireError::VarintOverflow);
        }
        result |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Ok(result);
        }
    }
    Err(WireError::VarintOverflow)
}

fn take<'a>(input: &'a [u8], offset: &mut usize, length: usize) -> Result<&'a [u8], WireError> {
    let end = offset.checked_add(length).ok_or(WireError::Truncated)?;
    let value = input.get(*offset..end).ok_or(WireError::Truncated)?;
    *offset = end;
    Ok(value)
}

pub fn decode_wire(input: &[u8]) -> Result<Vec<WireField<'_>>, WireError> {
    let mut offset = 0;
    let mut fields = Vec::new();
    while offset < input.len() {
        let key = varint(input, &mut offset)?;
        let number = key >> 3;
        if number == 0 || number > 0x1fff_ffff {
            return Err(WireError::InvalidField);
        }
        let value = match (key & 7) as u8 {
            0 => WireValue::Varint(varint(input, &mut offset)?),
            1 => WireValue::Fixed64(take(input, &mut offset, 8)?.try_into().unwrap()),
            2 => {
                let length = usize::try_from(varint(input, &mut offset)?).map_err(|_| WireError::Truncated)?;
                WireValue::Bytes(take(input, &mut offset, length)?)
            }
            5 => WireValue::Fixed32(take(input, &mut offset, 4)?.try_into().unwrap()),
            wire => return Err(WireError::UnsupportedWireType(wire)),
        };
        fields.push(WireField {
            number: number as u32,
            value,
        });
    }
    Ok(fields)
}

pub fn wire_shape(data: &[u8], depth: u8) -> String {
    let Ok(fields) = decode_wire(data) else {
        return format!("bytes({})", data.len());
    };
    let parts: Vec<String> = fields
        .iter()
        .map(|f| match f.value {
            WireValue::Varint(u64::MAX) => format!("{}=-1", f.number),
            WireValue::Varint(v) if v <= 0xFFFF => format!("{}={v}", f.number),
            WireValue::Varint(_) => format!("{}=big", f.number),
            WireValue::Fixed32(_) => format!("{}:f32", f.number),
            WireValue::Fixed64(_) => format!("{}:f64", f.number),
            WireValue::Bytes(b) => format!("{}:{}", f.number, bytes_shape(b, depth)),
        })
        .collect();
    format!("{{{}}}", parts.join(","))
}

fn bytes_shape(b: &[u8], depth: u8) -> String {
    let printable = !b.is_empty() && std::str::from_utf8(b).is_ok_and(|t| t.chars().all(|c| !c.is_control()));
    if printable {
        return format!("str({})", b.len());
    }
    if depth > 0
        && !b.is_empty()
        && decode_wire(b).is_ok_and(|f| !f.is_empty() && f.iter().all(|x| (1..=128).contains(&x.number)))
    {
        return wire_shape(b, depth - 1);
    }
    format!("bytes({})", b.len())
}

pub fn json_shape(value: &serde_json::Value, depth: u8) -> String {
    use base64::Engine;
    use serde_json::Value;
    match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => match n.as_i64() {
            Some(v) if v.abs() <= 0xFFFF => v.to_string(),
            _ => "num".into(),
        },
        Value::String(t) => {
            if depth > 0 {
                if let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str::<Value>(t) {
                    return format!("json{}", json_shape(&inner, depth - 1));
                }
                if t.len() >= 8 && t.len() % 4 == 0 {
                    if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(t) {
                        if decode_wire(&raw).is_ok_and(|f| !f.is_empty()) {
                            return format!("b64{}", wire_shape(&raw, depth - 1));
                        }
                    }
                }
            }
            format!("str({})", t.len())
        }
        Value::Array(items) => {
            let first = items
                .first()
                .map(|v| json_shape(v, depth.saturating_sub(1)))
                .unwrap_or_default();
            format!("[{}*{}]", items.len(), first)
        }
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{k}:{}", json_shape(&map[k], depth.saturating_sub(1))))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}
