//! Minimal binary property list writer: one dictionary of string keys to string or real values,
//! the body AirPlay 2 receivers expect for `POST /play`.

pub(crate) enum Value<'a> {
    Text(&'a str),
    Real(f64),
    Int(u32),
    Bool(bool),
}

fn string_object(text: &str) -> Vec<u8> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + 4);
    if bytes.len() < 15 {
        out.push(0x50 | bytes.len() as u8);
    } else {
        out.push(0x5F);
        out.extend_from_slice(&int_object(bytes.len() as u64));
    }
    out.extend_from_slice(bytes);
    out
}

fn int_object(value: u64) -> Vec<u8> {
    if value <= 0xFF {
        vec![0x10, value as u8]
    } else if value <= 0xFFFF {
        let mut v = vec![0x11];
        v.extend_from_slice(&(value as u16).to_be_bytes());
        v
    } else {
        let mut v = vec![0x12];
        v.extend_from_slice(&(value as u32).to_be_bytes());
        v
    }
}

/// Encode `entries` as a binary plist dictionary.
pub(crate) fn dictionary(entries: &[(&str, Value<'_>)]) -> Vec<u8> {
    let count = entries.len();
    // Objects: the dictionary, then keys, then values. References are one byte (< 256 objects).
    let mut objects: Vec<Vec<u8>> = Vec::with_capacity(1 + 2 * count);
    let mut dict = vec![if count < 15 { 0xD0 | count as u8 } else { 0xDF }];
    if count >= 15 {
        dict.extend_from_slice(&int_object(count as u64));
    }
    dict.extend((1..=count).map(|i| i as u8));
    dict.extend((count + 1..=2 * count).map(|i| i as u8));
    objects.push(dict);
    objects.extend(entries.iter().map(|(key, _)| string_object(key)));
    for (_, value) in entries {
        objects.push(match value {
            Value::Text(text) => string_object(text),
            Value::Int(value) => int_object(u64::from(*value)),
            Value::Bool(value) => vec![if *value { 0x09 } else { 0x08 }],
            Value::Real(real) => {
                let mut v = vec![0x23];
                v.extend_from_slice(&real.to_be_bytes());
                v
            }
        });
    }
    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for object in &objects {
        offsets.push(out.len());
        out.extend_from_slice(object);
    }
    let table = out.len();
    let wide = table > 0xFF;
    for offset in &offsets {
        if wide {
            out.extend_from_slice(&(*offset as u16).to_be_bytes());
        } else {
            out.push(*offset as u8);
        }
    }
    // Trailer: unused, offset size, reference size, object count, top object, table offset.
    out.extend_from_slice(&[0; 6]);
    out.push(if wide { 2 } else { 1 });
    out.push(1);
    out.extend_from_slice(&(objects.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&(table as u64).to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_a_dictionary_with_a_valid_trailer() {
        let plist = dictionary(&[
            (
                "Content-Location",
                Value::Text("http://192.168.1.10:8080/abc/live.m3u8"),
            ),
            ("Start-Position", Value::Real(0.0)),
        ]);
        assert!(plist.starts_with(b"bplist00"));
        assert_eq!(plist[8], 0xD2, "dictionary with two entries");
        let trailer = &plist[plist.len() - 32..];
        assert_eq!(u64::from_be_bytes(trailer[8..16].try_into().unwrap()), 5);
        if std::env::var_os("UNYCAST_WRITE_BPLIST").is_some() {
            std::fs::write(std::env::var("UNYCAST_WRITE_BPLIST").unwrap(), &plist).unwrap();
        }
    }
}

/// Integer value of `key` in a top-level binary plist dictionary (e.g. `eventPort`).
pub(crate) fn integer(data: &[u8], key: &str) -> Option<u64> {
    if !data.starts_with(b"bplist00") || data.len() < 40 {
        return None;
    }
    let trailer = &data[data.len() - 32..];
    let offset_size = usize::from(trailer[6]);
    let ref_size = usize::from(trailer[7]);
    let count = usize::try_from(u64::from_be_bytes(trailer[8..16].try_into().ok()?)).ok()?;
    let top = usize::try_from(u64::from_be_bytes(trailer[16..24].try_into().ok()?)).ok()?;
    let table = usize::try_from(u64::from_be_bytes(trailer[24..32].try_into().ok()?)).ok()?;
    let read_be = |at: usize, size: usize| -> Option<usize> {
        let bytes = data.get(at..at + size)?;
        Some(
            bytes
                .iter()
                .fold(0usize, |acc, b| (acc << 8) | usize::from(*b)),
        )
    };
    let object = |index: usize| -> Option<usize> {
        if index >= count {
            return None;
        }
        read_be(table + index * offset_size, offset_size)
    };
    // Length of a container/string: low nibble, or an int object after the marker.
    let length = |at: usize| -> Option<(usize, usize)> {
        let marker = *data.get(at)?;
        if marker & 0x0F != 0x0F {
            return Some((usize::from(marker & 0x0F), at + 1));
        }
        let int_marker = *data.get(at + 1)?;
        let size = 1usize << (int_marker & 0x0F);
        Some((read_be(at + 2, size)?, at + 2 + size))
    };
    let dict = object(top)?;
    if data.get(dict)? & 0xF0 != 0xD0 {
        return None;
    }
    let (entries, start) = length(dict)?;
    for i in 0..entries {
        let key_ref = read_be(start + i * ref_size, ref_size)?;
        let key_at = object(key_ref)?;
        let (key_len, key_start) = length(key_at)?;
        if data.get(key_at)? & 0xF0 != 0x50
            || data.get(key_start..key_start + key_len)? != key.as_bytes()
        {
            continue;
        }
        let value_ref = read_be(start + (entries + i) * ref_size, ref_size)?;
        let value_at = object(value_ref)?;
        let marker = *data.get(value_at)?;
        if marker & 0xF0 != 0x10 {
            return None;
        }
        let size = 1usize << (marker & 0x0F);
        return read_be(value_at + 1, size).map(|v| v as u64);
    }
    None
}

#[cfg(test)]
mod reader_tests {
    use super::*;

    #[test]
    fn reads_an_integer_back() {
        let plist = dictionary(&[("name", Value::Text("x")), ("eventPort", Value::Int(51234))]);
        assert_eq!(integer(&plist, "eventPort"), Some(51234));
        assert_eq!(integer(&plist, "missing"), None);
    }
}
