//! Number and byte parsers, bad value is usage error with exit 2

use std::time::Duration;

use opi_protocol::MAX_MEMORY_BLOCK_BYTES;

/// Parse address or register value, decimal or 0x hex
pub fn u64_value(text: &str) -> Result<u64, String> {
    // Digits only, radix parser accepts leading plus
    let parsed = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) if hex.bytes().all(|digit| digit.is_ascii_hexdigit()) => {
            u64::from_str_radix(hex, 16).ok()
        }
        None if text.bytes().all(|digit| digit.is_ascii_digit()) => text.parse().ok(),
        _ => None,
    };
    parsed.ok_or_else(|| format!("`{text}` is not a decimal or 0x-hex number of at most 64 bits"))
}

/// Parse memory read length, 1 to block max, decimal or 0x hex
pub fn length(text: &str) -> Result<usize, String> {
    let length = u64_value(text)?;
    usize::try_from(length)
        .ok()
        .filter(|length| (1..=MAX_MEMORY_BLOCK_BYTES).contains(length))
        .ok_or_else(|| {
            format!("the length must be 1 to {MAX_MEMORY_BLOCK_BYTES} bytes, not {length}")
        })
}

/// Parse a time in seconds, whole or decimal, above 0
pub fn seconds(text: &str) -> Result<Duration, String> {
    // Digits and point only, float parser accepts signs, inf and nan
    Some(text)
        .filter(|text| {
            text.bytes()
                .all(|byte| byte.is_ascii_digit() || byte == b'.')
        })
        .and_then(|text| text.parse().ok())
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok())
        .filter(|time| !time.is_zero())
        .ok_or_else(|| format!("`{text}` is not a number of seconds above 0"))
}

/// Memory write bytes as one value, not one argument per byte
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bytes(pub Vec<u8>);

/// Parse memory write bytes, two hex digits per byte, 1 to block max
pub fn bytes(text: &str) -> Result<Bytes, String> {
    let digits = text.as_bytes();
    if digits.is_empty() || !digits.len().is_multiple_of(2) {
        return Err(format!(
            "the bytes must be hex digits, two per byte, not {} digits",
            digits.len()
        ));
    }
    if digits.len() / 2 > MAX_MEMORY_BLOCK_BYTES {
        return Err(format!(
            "at most {MAX_MEMORY_BLOCK_BYTES} bytes, not {}",
            digits.len() / 2
        ));
    }
    digits
        .chunks(2)
        .map(|pair| {
            std::str::from_utf8(pair)
                .ok()
                .filter(|pair| pair.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or_else(|| format!("`{}` is not a hex byte", String::from_utf8_lossy(pair)))
        })
        .collect::<Result<_, _>>()
        .map(Bytes)
}
