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
pub const ZHEX: u8 = b'B';

/// 标准 CRC-16/XMODEM（多项式 0x1021，初值 0x0000）
pub fn crc16_xmodem(data: &[u8]) -> u16 {
    let mut crc: u16 = 0;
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
}
