//! Binary property lists: the bodies of AirPlay 2 requests and answers.

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Text(String),
    Real(f64),
    Int(u64),
    Bool(bool),
    Data(Vec<u8>),
    Array(Vec<Value>),
    Dict(Vec<(String, Value)>),
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Value::Text(text.to_owned())
    }
}

impl Value {
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn int(&self) -> Option<u64> {
        match self {
            Value::Int(value) => Some(*value),
            _ => None,
        }
    }

    #[cfg(test)]
    pub fn text(&self) -> Option<&str> {
        match self {
            Value::Text(value) => Some(value),
            _ => None,
        }
    }

    /// Structure for traces: numbers and what identifies a kind of receiver, never its name,
    /// identifiers or keys.
    pub fn outline(&self) -> String {
        const SHOWN: [&str; 4] = ["features", "model", "sourceVersion", "osBuildVersion"];
        match self {
            Value::Dict(entries) => {
                let entries: Vec<String> = entries
                    .iter()
                    .map(|(key, value)| match value {
                        Value::Text(text) if SHOWN.contains(&key.as_str()) => {
                            format!("{key}={text}")
                        }
                        value => format!("{key}={}", value.outline()),
                    })
                    .collect();
                format!("{{{}}}", entries.join(" "))
            }
            Value::Array(items) => {
                let items: Vec<String> = items.iter().take(8).map(Value::outline).collect();
                format!("[{}]", items.join(" "))
            }
            Value::Int(value) => value.to_string(),
            Value::Bool(value) => value.to_string(),
            Value::Real(value) => value.to_string(),
            Value::Text(_) => "text".into(),
            Value::Data(data) => format!("data({})", data.len()),
        }
    }

    pub fn array(&self) -> &[Value] {
        match self {
            Value::Array(items) => items,
            _ => &[],
        }
    }
}

/// Dictionary from `(key, value)` pairs.
pub(crate) fn dict<const N: usize>(entries: [(&str, Value); N]) -> Value {
    Value::Dict(
        entries
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect(),
    )
}

/// Marker with a length: the low nibble, or an integer object after it.
fn sized(kind: u8, length: usize) -> Vec<u8> {
    if length < 15 {
        return vec![kind | length as u8];
    }
    let mut out = vec![kind | 0x0F];
    out.extend(int_object(length as u64));
    out
}

fn int_object(value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let (marker, skip) = match value {
        0..=0xFF => (0x10, 7),
        0x100..=0xFFFF => (0x11, 6),
        0x1_0000..=0xFFFF_FFFF => (0x12, 4),
        _ => (0x13, 0),
    };
    let mut out = vec![marker];
    out.extend_from_slice(&bytes[skip..]);
    out
}

fn string_object(text: &str) -> Vec<u8> {
    if text.is_ascii() {
        let mut out = sized(0x50, text.len());
        out.extend_from_slice(text.as_bytes());
        return out;
    }
    let units: Vec<u16> = text.encode_utf16().collect();
    let mut out = sized(0x60, units.len());
    out.extend(units.iter().flat_map(|unit| unit.to_be_bytes()));
    out
}

/// An object, its references still as object numbers.
struct Flat {
    head: Vec<u8>,
    references: Vec<usize>,
}

fn flatten(value: &Value, objects: &mut Vec<Flat>) -> usize {
    let index = objects.len();
    objects.push(Flat {
        head: Vec::new(),
        references: Vec::new(),
    });
    let mut references = Vec::new();
    let head = match value {
        Value::Text(text) => string_object(text),
        Value::Int(value) => int_object(*value),
        Value::Bool(value) => vec![if *value { 0x09 } else { 0x08 }],
        Value::Real(real) => {
            let mut out = vec![0x23];
            out.extend_from_slice(&real.to_be_bytes());
            out
        }
        Value::Data(data) => {
            let mut out = sized(0x40, data.len());
            out.extend_from_slice(data);
            out
        }
        Value::Array(items) => {
            references.extend(items.iter().map(|item| flatten(item, objects)));
            sized(0xA0, items.len())
        }
        Value::Dict(entries) => {
            for (key, _) in entries {
                references.push(objects.len());
                objects.push(Flat {
                    head: string_object(key),
                    references: Vec::new(),
                });
            }
            for (_, value) in entries {
                references.push(flatten(value, objects));
            }
            sized(0xD0, entries.len())
        }
    };
    objects[index] = Flat { head, references };
    index
}

pub(crate) fn encode(value: &Value) -> Vec<u8> {
    let mut objects = Vec::new();
    flatten(value, &mut objects);
    let reference_size = if objects.len() <= 0xFF { 1 } else { 2 };
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for object in &objects {
        offsets.push(out.len() as u32);
        out.extend_from_slice(&object.head);
        for reference in &object.references {
            out.extend_from_slice(&(*reference as u16).to_be_bytes()[2 - reference_size..]);
        }
    }
    let table = out.len();
    for offset in &offsets {
        out.extend_from_slice(&offset.to_be_bytes());
    }
    // Trailer: unused, offset size, reference size, object count, top object, table offset.
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, 4, reference_size as u8]);
    out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&(table as u64).to_be_bytes());
    out
}

/// Encode `entries` as a binary plist dictionary.
pub(crate) fn dictionary<const N: usize>(entries: [(&str, Value); N]) -> Vec<u8> {
    encode(&dict(entries))
}

/// Limits on what a receiver can make us build from one answer.
const MAX_DEPTH: usize = 12;
const MAX_VALUES: usize = 20_000;

struct Reader<'a> {
    data: &'a [u8],
    offset_size: usize,
    reference_size: usize,
    count: usize,
    table: usize,
    left: usize,
}

impl Reader<'_> {
    fn unsigned(&self, at: usize, size: usize) -> Option<usize> {
        let bytes = self.data.get(at..at.checked_add(size)?)?;
        if size > 8 {
            return None;
        }
        let value = bytes.iter().fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
        usize::try_from(value).ok()
    }

    fn length(&self, at: usize) -> Option<(usize, usize)> {
        let marker = *self.data.get(at)?;
        if marker & 0x0F != 0x0F {
            return Some((usize::from(marker & 0x0F), at + 1));
        }
        let size = 1usize << (*self.data.get(at + 1)? & 0x0F).min(4);
        Some((self.unsigned(at + 2, size)?, at + 2 + size))
    }

    fn references(&self, start: usize, count: usize) -> Option<Vec<usize>> {
        if count > self.data.len() {
            return None;
        }
        (0..count)
            .map(|i| self.unsigned(start + i * self.reference_size, self.reference_size))
            .collect()
    }

    fn object(&mut self, index: usize, depth: usize) -> Option<Value> {
        if index >= self.count || depth > MAX_DEPTH || self.left == 0 {
            return None;
        }
        self.left -= 1;
        let entry = index
            .checked_mul(self.offset_size)?
            .checked_add(self.table)?;
        let at = self.unsigned(entry, self.offset_size)?;
        let marker = *self.data.get(at)?;
        Some(match marker >> 4 {
            0x0 => Value::Bool(marker == 0x09),
            0x1 => {
                let size = 1usize << (marker & 0x0F).min(4);
                // 16-byte integers hold unsigned 64-bit values: the low half counts.
                let bytes = self.data.get(at + 1..at + 1 + size)?;
                let low = &bytes[size.saturating_sub(8)..];
                Value::Int(low.iter().fold(0, |acc, b| (acc << 8) | u64::from(*b)))
            }
            0x2 if marker == 0x22 => Value::Real(f64::from(f32::from_be_bytes(
                self.data.get(at + 1..at + 5)?.try_into().ok()?,
            ))),
            0x2 | 0x3 => Value::Real(f64::from_be_bytes(
                self.data.get(at + 1..at + 9)?.try_into().ok()?,
            )),
            0x4 | 0x5 => {
                let (length, start) = self.length(at)?;
                let bytes = self.data.get(start..start.checked_add(length)?)?;
                if marker >> 4 == 0x4 {
                    Value::Data(bytes.to_vec())
                } else {
                    Value::Text(String::from_utf8_lossy(bytes).into_owned())
                }
            }
            0x6 => {
                let (length, start) = self.length(at)?;
                let end = start.checked_add(length.checked_mul(2)?)?;
                let units: Vec<u16> = self
                    .data
                    .get(start..end)?
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                Value::Text(String::from_utf16_lossy(&units))
            }
            0xA => {
                let (length, start) = self.length(at)?;
                let items = self.references(start, length)?;
                Value::Array(
                    items
                        .into_iter()
                        .map(|item| self.object(item, depth + 1))
                        .collect::<Option<_>>()?,
                )
            }
            0xD => {
                let (length, start) = self.length(at)?;
                let keys = self.references(start, length)?;
                let values = self.references(start + length * self.reference_size, length)?;
                let mut entries = Vec::with_capacity(length);
                for (key, value) in keys.into_iter().zip(values) {
                    let Value::Text(key) = self.object(key, depth + 1)? else {
                        return None;
                    };
                    entries.push((key, self.object(value, depth + 1)?));
                }
                Value::Dict(entries)
            }
            _ => return None,
        })
    }
}

pub(crate) fn decode(data: &[u8]) -> Option<Value> {
    if !data.starts_with(b"bplist00") || data.len() < 40 {
        return None;
    }
    let trailer = &data[data.len() - 32..];
    let number =
        |at: usize| usize::try_from(u64::from_be_bytes(trailer[at..at + 8].try_into().ok()?)).ok();
    let mut reader = Reader {
        data,
        offset_size: usize::from(trailer[6]),
        reference_size: usize::from(trailer[7]),
        count: number(8)?,
        table: number(24)?,
        left: MAX_VALUES,
    };
    reader.object(number(16)?, 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_nested_values() {
        let value = dict([
            ("name", "Città".into()),
            ("long", "a text longer than fifteen bytes".into()),
            ("id", Value::Int(0x7FFF_1234_5678_9ABC)),
            ("port", Value::Int(51234)),
            ("rate", Value::Real(1.5)),
            ("yes", Value::Bool(true)),
            ("key", Value::Data(vec![7; 32])),
            (
                "streams",
                Value::Array(vec![dict([("type", Value::Int(110))]), Value::Bool(false)]),
            ),
        ]);
        assert_eq!(decode(&encode(&value)), Some(value));
    }

    #[test]
    fn traces_hide_names_and_keys() {
        let value = dict([
            ("name", "Sala di Anna".into()),
            ("model", "QE55".into()),
            ("pk", Value::Data(vec![1; 32])),
            (
                "streams",
                Value::Array(vec![dict([("type", Value::Int(96))])]),
            ),
        ]);
        assert_eq!(
            value.outline(),
            "{name=text model=QE55 pk=data(32) streams=[{type=96}]}"
        );
    }

    #[test]
    fn round_trips_more_than_255_objects() {
        let value = Value::Array((0..400).map(Value::Int).collect());
        assert_eq!(decode(&encode(&value)), Some(value));
    }

    /// Written by Python's plistlib: `{"features": 1, "displays": [{"widthPixels": 1920}]}`.
    #[test]
    fn reads_a_plist_from_another_writer() {
        let hex = "62706c6973743030d20102030758646973706c617973586665617475726573a104d105065b7769647468506978656c731107801001080d161f212430330000000000000101000000000000000800000000000000000000000000000035";
        let data: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        let value = decode(&data).unwrap();
        assert_eq!(value.get("features").unwrap().int(), Some(1));
        let display = &value.get("displays").unwrap().array()[0];
        assert_eq!(display.get("widthPixels").unwrap().int(), Some(1920));
    }

    #[test]
    fn refuses_damaged_and_cyclic_data_without_panicking() {
        let good = encode(&dict([(
            "streams",
            Value::Array(vec![Value::Int(1), "text".into()]),
        )]));
        for length in 0..good.len() {
            let _ = decode(&good[..length]);
        }
        for at in 0..good.len() {
            for byte in [0, 0x5F, 0xAF, 0xDF, 0xFF] {
                let mut bad = good.clone();
                bad[at] = byte;
                let _ = decode(&bad);
            }
        }
        // An array that holds itself.
        let mut cyclic = b"bplist00\xA1\x00\x08".to_vec();
        cyclic.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]);
        for number in [1u64, 0, 10] {
            cyclic.extend_from_slice(&number.to_be_bytes());
        }
        assert_eq!(decode(&cyclic), None);
    }
}
