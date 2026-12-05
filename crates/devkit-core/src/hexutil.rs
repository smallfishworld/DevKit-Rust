use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EndianEncoding {
    pub bits: u8,
    pub le_hex: String,
    pub be_hex: String,
    pub truncated: bool,
}

pub fn format_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{:02X}", b))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn parse_hex(input: &str) -> Result<Vec<u8>, String> {
    let cleaned = input.replace("0x", " ").replace("0X", " ");
    let compact: String = cleaned.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    if !compact.len().is_multiple_of(2) {
        return Err("十六进制字符数量必须为偶数".into());
    }
    let mut out = Vec::with_capacity(compact.len() / 2);
    for i in (0..compact.len()).step_by(2) {
        let b = u8::from_str_radix(&compact[i..i + 2], 16)
            .map_err(|_| "包含非法十六进制字节".to_string())?;
        out.push(b);
    }
    Ok(out)
}

/// 将有符号 64 位整数按补码编码为 16/32/64 位大小端字节序列，并标明是否发生低位截断
pub fn encode_signed_endian(value: i64, bits: u8) -> Result<EndianEncoding, String> {
    let (le, be, truncated) = match bits {
        16 => {
            let v = value as i16;
            let trunc = value < i64::from(i16::MIN) || value > i64::from(i16::MAX);
            (v.to_le_bytes().to_vec(), v.to_be_bytes().to_vec(), trunc)
        }
        32 => {
            let v = value as i32;
            let trunc = value < i64::from(i32::MIN) || value > i64::from(i32::MAX);
            (v.to_le_bytes().to_vec(), v.to_be_bytes().to_vec(), trunc)
        }
        64 => (value.to_le_bytes().to_vec(), value.to_be_bytes().to_vec(), false),
        _ => return Err(format!("不支持的位宽: {bits}")),
    };
    Ok(EndianEncoding {
        bits,
        le_hex: format_hex(&le),
        be_hex: format_hex(&be),
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_negative_twos_complement_and_flags_truncation() {
        let r16 = encode_signed_endian(-1, 16).unwrap();
        assert_eq!(r16.le_hex, "FF FF");
        assert_eq!(r16.be_hex, "FF FF");
        assert!(!r16.truncated);

        let r32 = encode_signed_endian(0x1234_5678, 32).unwrap();
        assert_eq!(r32.le_hex, "78 56 34 12");
        assert_eq!(r32.be_hex, "12 34 56 78");

        let trunc = encode_signed_endian(100_000, 16).unwrap();
        assert!(trunc.truncated);
    }

    #[test]
    fn roundtrips_hex_bytes() {
        let parsed = parse_hex("0xDE 0xAD BE EF").unwrap();
        assert_eq!(parsed, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        assert_eq!(format_hex(&parsed), "DE AD BE EF");
    }
}
