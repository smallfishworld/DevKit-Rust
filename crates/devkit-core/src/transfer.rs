/// YMODEM / ZMODEM 串口文件传输核心帧与 CRC-16/XMODEM 校验实现
pub const SOH: u8 = 0x01;
pub const STX: u8 = 0x02;
pub const EOT: u8 = 0x04;
pub const ACK: u8 = 0x06;
pub const NAK: u8 = 0x15;
pub const CAN: u8 = 0x18;
pub const CRC_REQ: u8 = b'C';

pub const ZPAD: u8 = b'*';
pub const ZDLE: u8 = 0x18;
pub const ZBIN: u8 = b'A';
pub const ZHEX: u8 = b'B';
pub const ZBIN32: u8 = b'C';

pub const ZRQINIT: u8 = 0;
pub const ZRINIT: u8 = 1;
pub const ZSINIT: u8 = 2;
pub const ZACK: u8 = 3;
pub const ZFILE: u8 = 4;
pub const ZSKIP: u8 = 5;
pub const ZNAK: u8 = 6;
pub const ZABORT: u8 = 7;
pub const ZFIN: u8 = 8;
pub const ZRPOS: u8 = 9;
pub const ZDATA: u8 = 10;
pub const ZEOF: u8 = 11;
pub const ZFERR: u8 = 12;
pub const ZCRC: u8 = 13;
pub const ZCHALLENGE: u8 = 14;
pub const ZCOMPL: u8 = 15;
pub const ZCAN: u8 = 16;
pub const ZFREECNT: u8 = 17;
pub const ZCOMMAND: u8 = 18;

pub const ZCRCE: u8 = b'h';
pub const ZCRCG: u8 = b'i';
pub const ZCRCQ: u8 = b'j';
pub const ZCRCW: u8 = b'k';
pub const ZRUB0: u8 = b'l';
pub const ZRUB1: u8 = b'm';

pub const ZMODEM_CANFDX: u8 = 0x01;
pub const ZMODEM_CANOVIO: u8 = 0x02;
pub const ZMODEM_CANFC32: u8 = 0x20;
pub const ZMODEM_XON: u8 = 0x11;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ZmodemHeader {
    pub frame_type: u8,
    pub data: [u8; 4],
    pub use_crc32: bool,
}

impl ZmodemHeader {
    pub fn position(&self) -> u32 {
        u32::from_le_bytes(self.data)
    }

    pub fn supports_crc32(&self) -> bool {
        (self.data[3] & ZMODEM_CANFC32) != 0
    }
}

/// 标准 CRC-16/XMODEM（多项式 0x1021，初值 0x0000）
pub fn crc16_xmodem(data: &[u8]) -> u16 {
    crc16_xmodem_update(0, data)
}

pub fn crc16_xmodem_update(mut crc: u16, data: &[u8]) -> u16 {
    for &b in data {
        crc ^= (b as u16) << 8;
        for _ in 0..8 {
            if (crc & 0x8000) != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// 标准 ZMODEM CRC-32（IEEE 802.3 反射多项式 0xEDB88320，初值 0xFFFFFFFF，末值取反）
pub fn crc32_zmodem(data: &[u8]) -> u32 {
    !crc32_zmodem_step(0xFFFF_FFFF, data)
}

pub fn crc32_zmodem_with_end(data: &[u8], frame_end: u8) -> u32 {
    let mid = crc32_zmodem_step(0xFFFF_FFFF, data);
    !crc32_zmodem_step(mid, &[frame_end])
}

fn crc32_zmodem_step(mut crc: u32, data: &[u8]) -> u32 {
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// ZDLE 转义编码：保护控制字符（ZDLE/DLE/XON/XOFF 及 `@\r`）避免链路吞字节
pub fn zdle_encode(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 16);
    let mut last: u8 = 0;
    for &b in raw {
        let must_escape = matches!(b, ZDLE | 0x10 | 0x11 | 0x13 | 0x90 | 0x91 | 0x93)
            || ((b == 0x0D || b == 0x8D) && (last & 0x7F) == b'@');
        if must_escape {
            out.push(ZDLE);
            let escaped = b ^ 0x40;
            out.push(escaped);
            last = escaped;
        } else {
            out.push(b);
            last = b;
        }
    }
    out
}

/// 打包 ZMODEM 十六进制帧头（`ZHEX`，恒使用 CRC-16）
pub fn build_zmodem_hex_header(frame_type: u8, data: [u8; 4]) -> Vec<u8> {
    let raw = [frame_type, data[0], data[1], data[2], data[3]];
    let crc = crc16_xmodem(&raw);
    let mut bytes = [0u8; 7];
    bytes[..5].copy_from_slice(&raw);
    bytes[5] = (crc >> 8) as u8;
    bytes[6] = (crc & 0xFF) as u8;

    let mut out = Vec::with_capacity(24);
    out.extend_from_slice(&[ZPAD, ZPAD, ZDLE, ZHEX]);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in bytes {
        out.push(HEX[(b >> 4) as usize]);
        out.push(HEX[(b & 0x0F) as usize]);
    }
    out.extend_from_slice(b"\r\n");
    if frame_type != ZFIN && frame_type != ZACK {
        out.push(ZMODEM_XON);
    }
    out
}

/// 打包 ZMODEM 二进制帧头（`ZBIN` CRC-16 或 `ZBIN32` CRC-32）
pub fn build_zmodem_bin_header(frame_type: u8, data: [u8; 4], use_crc32: bool) -> Vec<u8> {
    let raw = [frame_type, data[0], data[1], data[2], data[3]];
    let mut out = Vec::with_capacity(24);
    out.push(ZPAD);
    out.push(ZDLE);
    if use_crc32 {
        out.push(ZBIN32);
        let crc = crc32_zmodem(&raw);
        let mut buf = [0u8; 9];
        buf[..5].copy_from_slice(&raw);
        buf[5..9].copy_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&zdle_encode(&buf));
    } else {
        out.push(ZBIN);
        let crc = crc16_xmodem(&raw);
        let mut buf = [0u8; 7];
        buf[..5].copy_from_slice(&raw);
        buf[5..7].copy_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&zdle_encode(&buf));
    }
    out
}

/// 打包 ZMODEM 数据子包（payload + ZDLE + frame_end + CRC-16/32）
pub fn build_zmodem_subpacket(payload: &[u8], frame_end: u8, use_crc32: bool) -> Vec<u8> {
    let mut out = zdle_encode(payload);
    out.push(ZDLE);
    out.push(frame_end);
    if use_crc32 {
        let crc = crc32_zmodem_with_end(payload, frame_end);
        out.extend_from_slice(&zdle_encode(&crc.to_le_bytes()));
    } else {
        let crc = crc16_xmodem_update(crc16_xmodem(payload), &[frame_end]);
        out.extend_from_slice(&zdle_encode(&crc.to_be_bytes()));
    }
    if frame_end == ZCRCW {
        out.push(ZMODEM_XON);
    }
    out
}

/// ZMODEM 强制取消序列（8×CAN + 8×BS + NUL）
pub fn build_zmodem_cancel_seq() -> Vec<u8> {
    vec![
        ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, ZDLE, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08, 0x08,
        0x08, 0x00,
    ]
}

/// 打包 YMODEM 数据帧（128 字节 SOH 或 1024 字节 STX），不足部分按约定填充
pub fn build_ymodem_block(seq: u8, payload: &[u8], use_1k: bool, pad_byte: u8) -> Vec<u8> {
    let block_size = if use_1k { 1024 } else { 128 };
    let mut data = vec![pad_byte; block_size];
    let copy_len = payload.len().min(block_size);
    data[..copy_len].copy_from_slice(&payload[..copy_len]);

    let crc = crc16_xmodem(&data);
    let mut frame = Vec::with_capacity(block_size + 5);
    frame.push(if use_1k { STX } else { SOH });
    frame.push(seq);
    frame.push(!seq);
    frame.extend_from_slice(&data);
    frame.push((crc >> 8) as u8);
    frame.push((crc & 0xFF) as u8);
    frame
}

/// 构建 YMODEM Block 0 文件头帧（`filename\0filesize\0`）
pub fn build_ymodem_header_block(filename: &str, file_size: u64) -> Vec<u8> {
    let mut header = Vec::new();
    header.extend_from_slice(filename.as_bytes());
    header.push(0);
    header.extend_from_slice(file_size.to_string().as_bytes());
    header.push(0);
    let use_1k = header.len() > 128;
    build_ymodem_block(0, &header, use_1k, 0x00)
}

/// 校验收到的 YMODEM 帧序号补码与 CRC-16
pub fn verify_ymodem_block(frame: &[u8]) -> Result<(u8, &[u8]), String> {
    if frame.len() < 5 {
        return Err("YMODEM 帧长度不足".into());
    }
    let expected_len = match frame[0] {
        SOH => 128 + 5,
        STX => 1024 + 5,
        other => return Err(format!("无效的 YMODEM 帧头: 0x{other:02X}")),
    };
    if frame.len() != expected_len {
        return Err("YMODEM 帧体长度不匹配".into());
    }
    let seq = frame[1];
    if seq.wrapping_add(frame[2]) != 0xFF {
        return Err("YMODEM 帧序号补码校验失败".into());
    }
    let data = &frame[3..expected_len - 2];
    let got_crc = u16::from_be_bytes([frame[expected_len - 2], frame[expected_len - 1]]);
    let calc_crc = crc16_xmodem(data);
    if got_crc != calc_crc {
        return Err("YMODEM CRC-16 校验失败".into());
    }
    Ok((seq, data))
}

/// 检测字节流中是否存在 ZMODEM 自动触发头（`**\x18B`）
pub fn detect_zmodem_auto_trigger(buf: &[u8]) -> bool {
    buf.windows(4).any(|w| w == [ZPAD, ZPAD, ZDLE, ZHEX])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_ymodem_header_and_data_blocks() {
        assert_eq!(crc16_xmodem(b"123456789"), 0x31C3);

        let hdr = build_ymodem_header_block("firmware.bin", 65536);
        let (seq, data) = verify_ymodem_block(&hdr).unwrap();
        assert_eq!(seq, 0);
        assert!(data.starts_with(b"firmware.bin\x0065536\0"));

        let mut blk = build_ymodem_block(1, b"hello-fw", true, 0x1A);
        let (seq1, data1) = verify_ymodem_block(&blk).unwrap();
        assert_eq!(seq1, 1);
        assert!(data1.starts_with(b"hello-fw"));

        // 篡改 1 字节必须触发 CRC 校验失败
        blk[10] ^= 0xFF;
        assert!(verify_ymodem_block(&blk).is_err());
    }

    #[test]
    fn detects_zmodem_header_trigger() {
        assert!(detect_zmodem_auto_trigger(b"rz\r**\x18B00000000000000\r\n"));
        assert!(!detect_zmodem_auto_trigger(b"normal serial text"));
    }

    #[test]
    fn computes_zmodem_crc32_and_encodes_headers_and_zdle() {
        assert_eq!(crc32_zmodem(b"123456789"), 0xCBF4_3926);

        let zrq = build_zmodem_hex_header(ZRQINIT, [0, 0, 0, 0]);
        assert!(zrq.starts_with(b"**\x18B00000000000000\r\n"));

        let escaped = zdle_encode(&[ZDLE, 0x11, 0x13, b'@', 0x0D, b'A']);
        assert_eq!(
            escaped,
            vec![ZDLE, ZDLE ^ 0x40, ZDLE, 0x11 ^ 0x40, ZDLE, 0x13 ^ 0x40, b'@', ZDLE, 0x0D ^ 0x40, b'A']
        );
    }
}
