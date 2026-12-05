use encoding_rs::{GB18030, GBK, UTF_16BE, UTF_16LE, UTF_8, WINDOWS_1252};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GbkEncodeResult {
    pub hex: String,
    pub bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GbkDecodeResult {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

pub fn gbk_encode(text: &str) -> GbkEncodeResult {
    let (cow, _, _) = GBK.encode(text);
    let hex = cow
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ");
    GbkEncodeResult {
        hex,
        bytes: cow.len(),
    }
}

pub fn gbk_decode(hex: &str) -> GbkDecodeResult {
    let cleaned = hex.replace("0x", " ").replace("0X", " ");
    let compact: String = cleaned
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .collect();
    if !compact.len().is_multiple_of(2) {
        return GbkDecodeResult { ok: false, text: None };
    }
    let mut bytes = Vec::with_capacity(compact.len() / 2);
    for i in (0..compact.len()).step_by(2) {
        if let Ok(b) = u8::from_str_radix(&compact[i..i + 2], 16) {
            bytes.push(b);
        } else {
            return GbkDecodeResult { ok: false, text: None };
        }
    }
    let (cow, _, _) = GBK.decode(&bytes);
    GbkDecodeResult {
        ok: true,
        text: Some(cow.into_owned()),
    }
}

pub fn decode_bytes(bytes: &[u8], encoding: &str) -> String {
    match encoding.to_ascii_lowercase().as_str() {
        "gbk" => GBK.decode(bytes).0.into_owned(),
        "gb18030" => GB18030.decode(bytes).0.into_owned(),
        "latin1" | "iso-8859-1" => WINDOWS_1252.decode(bytes).0.into_owned(),
        "utf16le" | "utf-16le" => UTF_16LE.decode(bytes).0.into_owned(),
        "utf16be" | "utf-16be" => UTF_16BE.decode(bytes).0.into_owned(),
        _ => UTF_8.decode(bytes).0.into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_gbk_chinese_text() {
        let enc = gbk_encode("嵌入式");
        assert_eq!(enc.bytes, 6);
        let dec = gbk_decode(&enc.hex);
        assert!(dec.ok);
        assert_eq!(dec.text.as_deref(), Some("嵌入式"));
    }

    #[test]
    fn rejects_odd_hex_length() {
        let dec = gbk_decode("A B C");
        assert!(!dec.ok);
    }
}
