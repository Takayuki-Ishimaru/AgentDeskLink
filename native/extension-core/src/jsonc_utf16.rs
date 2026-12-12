use std::borrow::Cow;

pub fn parser_source(source: &str) -> Cow<'_, str> {
    let bytes = source.as_bytes();
    let mut changed: Option<Vec<u8>> = None;
    let mut index = 0;
    let mut quoted = false;
    while index < bytes.len() {
        match bytes[index] {
            b'"' => quoted = !quoted,
            b'\\' if quoted => {
                if bytes.get(index + 1) == Some(&b'u')
                    && bytes
                        .get(index + 2..index + 6)
                        .and_then(hex)
                        .is_some_and(|unit| (0xd800..=0xdfff).contains(&unit))
                {
                    // Offsets always refer to the original source. This copy is
                    // only for the UTF-8 scanner, which cannot store lone surrogates.
                    changed.get_or_insert_with(|| bytes.to_vec())[index + 2..index + 6]
                        .copy_from_slice(b"FFFD");
                    index += 6;
                } else {
                    index += 2;
                }
                continue;
            }
            b'/' if !quoted => match bytes.get(index + 1) {
                Some(b'/') => {
                    index += 2;
                    while !matches!(bytes.get(index), Some(b'\r' | b'\n') | None) {
                        index += 1;
                    }
                    continue;
                }
                Some(b'*') => {
                    index += 2;
                    while index < bytes.len() && bytes.get(index..index + 2) != Some(b"*/") {
                        index += 1;
                    }
                    index += 2;
                    continue;
                }
                _ => {}
            },
            _ => {}
        }
        index += 1;
    }
    match changed {
        Some(bytes) => {
            Cow::Owned(String::from_utf8(bytes).expect("escape masking replaces only ASCII"))
        }
        None => Cow::Borrowed(source),
    }
}

pub fn string_units(token: &str) -> Option<Vec<u16>> {
    let inner = token.strip_prefix('"')?.strip_suffix('"')?;
    let bytes = inner.as_bytes();
    let mut result = Vec::new();
    let mut offset = 0;
    while offset < bytes.len() {
        let start = offset;
        while bytes
            .get(offset)
            .is_some_and(|&b| b >= 0x20 && b != b'"' && b != b'\\')
        {
            offset += 1;
        }
        result.extend(inner[start..offset].encode_utf16());
        if offset == bytes.len() {
            break;
        }
        if bytes[offset] != b'\\' {
            return None;
        }
        let escape = *bytes.get(offset + 1)?;
        offset += 2;
        result.push(match escape {
            b'"' | b'\\' | b'/' => u16::from(escape),
            b'b' => 8,
            b'f' => 12,
            b'n' => 10,
            b'r' => 13,
            b't' => 9,
            b'u' => {
                let unit = hex(bytes.get(offset..offset + 4)?)?;
                offset += 4;
                unit
            }
            _ => return None,
        });
    }
    Some(result)
}

fn hex(digits: &[u8]) -> Option<u16> {
    digits.iter().try_fold(0, |value, digit| {
        let digit = char::from(*digit).to_digit(16)? as u16;
        Some((value << 4) | digit)
    })
}
