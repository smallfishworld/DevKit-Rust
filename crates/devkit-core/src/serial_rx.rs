use crate::codec::decode_bytes;
use encoding_rs::{GB18030, GBK, WINDOWS_1252};
use std::borrow::Cow;
use std::ops::Range;

/// A session-scoped byte matcher. Never reset it on a view/encoding change.
pub struct SerialRxRedactor {
    patterns: [Vec<Vec<u8>>; 256],
    count: usize,
    tail: Vec<u8>,
    tail_masked: usize,
}

impl Default for SerialRxRedactor {
    fn default() -> Self {
        Self {
            patterns: std::array::from_fn(|_| Vec::new()),
            count: 0,
            tail: Vec::new(),
            tail_masked: 0,
        }
    }
}

pub struct SafeRx<'a> {
    bytes: Cow<'a, [u8]>,
    masks: Vec<Range<usize>>,
}

impl SerialRxRedactor {
    pub fn register_bytes(&mut self, secret: &[u8]) {
        if let Some(&first) = secret.first() {
            let bucket = &mut self.patterns[first as usize];
            if !bucket.iter().any(|p| p == secret) {
                bucket.push(secret.to_vec());
                self.count += 1;
            }
        }
    }

    pub fn register_text(&mut self, secret: &str) {
        if secret.is_empty() {
            return;
        }
        self.register_bytes(secret.as_bytes());
        // A device may echo the credential in any supported RX encoding.
        for enc in [GBK, GB18030, WINDOWS_1252] {
            let (bytes, _, errors) = enc.encode(secret);
            if !errors {
                self.register_bytes(&bytes);
            }
        }
        let le: Vec<u8> = secret.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let be: Vec<u8> = secret.encode_utf16().flat_map(u16::to_be_bytes).collect();
        self.register_bytes(&le);
        self.register_bytes(&be);
    }

    pub fn register_transport(&mut self, bytes: &[u8]) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            self.register_text(text.trim_matches(['\r', '\n']));
        } else {
            self.register_bytes(bytes);
        }
    }

    /// An unresolved prefix is ambiguous, so mark it at disconnect, never reveal it.
    pub fn finish(&mut self) -> SafeRx<'static> {
        let len = self.tail.len();
        self.tail.fill(0);
        self.tail.clear();
        self.tail_masked = 0;
        let mut masks = Vec::new();
        if len != 0 {
            masks.push(0..len);
        }
        SafeRx {
            bytes: Cow::Owned(vec![0; len]),
            masks,
        }
    }

    pub fn redact<'a>(&mut self, chunk: &'a [u8]) -> SafeRx<'a> {
        if self.count == 0 {
            return SafeRx {
                bytes: Cow::Borrowed(chunk),
                masks: Vec::new(),
            };
        }
        let input = if self.tail.is_empty() {
            Cow::Borrowed(chunk)
        } else {
            let mut joined = std::mem::take(&mut self.tail);
            joined.extend_from_slice(chunk);
            Cow::Owned(joined)
        };
        let mut masks = Vec::<Range<usize>>::new();
        if self.tail_masked != 0 {
            masks.push(0..self.tail_masked);
        }
        let mut emit_len = input.len();
        for i in 0..input.len() {
            let rest = &input[i..];
            let mut matched = 0;
            let mut partial = false;
            for p in &self.patterns[input[i] as usize] {
                if rest.starts_with(p) {
                    matched = matched.max(p.len());
                } else if p.starts_with(rest) {
                    partial = true;
                }
            }
            if matched != 0 {
                let end = i + matched;
                if let Some(last) = masks.last_mut().filter(|r| r.end >= i) {
                    last.end = last.end.max(end);
                } else {
                    masks.push(i..end);
                }
            }
            // Even a complete short match may be the prefix of a longer secret.
            if partial {
                emit_len = i;
                break;
            }
        }
        self.tail.extend_from_slice(&input[emit_len..]);
        self.tail_masked = masks.last().map_or(0, |r| r.end.saturating_sub(emit_len));
        masks.retain(|r| r.start < emit_len);
        for r in &mut masks {
            r.end = r.end.min(emit_len);
        }
        let mut bytes = match input {
            Cow::Borrowed(b) => Cow::Borrowed(&b[..emit_len]),
            Cow::Owned(mut b) => {
                b.truncate(emit_len);
                Cow::Owned(b)
            }
        };
        // Never return original secret bytes, even to callers using the wrong view.
        if !masks.is_empty() {
            let data = bytes.to_mut();
            for r in &masks {
                data[r.clone()].fill(0);
            }
        }
        SafeRx { bytes, masks }
    }
}

impl SafeRx<'_> {
    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }

    pub fn text(&self, encoding: &str) -> String {
        if self.masks.is_empty() {
            return decode_bytes(&self.bytes, encoding);
        }
        let mut text = String::new();
        let mut start = 0;
        for r in &self.masks {
            text.push_str(&decode_bytes(&self.bytes[start..r.start], encoding));
            text.push_str("[REDACTED]");
            start = r.end;
        }
        text.push_str(&decode_bytes(&self.bytes[start..], encoding));
        text
    }

    pub fn hex(&self, col: &mut usize) -> String {
        const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
        let mut out = String::with_capacity(self.bytes.len() * 3 + self.bytes.len() / 16 + 2);
        let mut masks = self.masks.iter().peekable();
        for (i, &b) in self.bytes.iter().enumerate() {
            while masks.peek().is_some_and(|r| r.end <= i) {
                masks.next();
            }
            if masks.peek().is_some_and(|r| r.start <= i) {
                out.push_str("**");
            } else {
                out.push(DIGITS[(b >> 4) as usize] as char);
                out.push(DIGITS[(b & 15) as usize] as char);
            }
            *col += 1;
            if *col == 16 {
                out.push_str("\r\n");
                *col = 0;
            } else {
                out.push(' ');
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_binary_is_exact_across_batches_and_encodings() {
        let data: Vec<u8> = (0..=255).collect();
        let expected: String = data
            .iter()
            .enumerate()
            .map(|(i, b)| format!("{b:02X}{}", if i % 16 == 15 { "\r\n" } else { " " }))
            .collect();
        for registered in [false, true] {
            let mut r = SerialRxRedactor::default();
            if registered {
                r.register_bytes(b"DemoPass42");
            }
            let mut col = 0;
            let actual: String = data.chunks(7).map(|b| r.redact(b).hex(&mut col)).collect();
            assert_eq!(actual, expected);
            assert_eq!(col, 0);
        }
    }

    #[test]
    fn every_split_and_mode_switch_masks_fake_secret() {
        let secret = b"DemoPass42";
        for split in 0..=secret.len() {
            for modes in [[false, false], [true, true], [true, false], [false, true]] {
                let mut r = SerialRxRedactor::default();
                r.register_text("DemoPass42");
                let mut display = String::new();
                let mut log = String::new();
                let mut col = 0;
                let first = [b"RX: ".as_slice(), &secret[..split]].concat();
                let second = [&secret[split..], b"\r\nOK"].concat();
                for (batch, hex) in [first, second].iter().zip(modes) {
                    let safe = r.redact(batch);
                    let text = safe.text("utf8");
                    log.push_str(&text);
                    if hex {
                        display.push_str(&safe.hex(&mut col));
                    } else {
                        col = 0;
                        display.push_str(&text);
                    }
                }
                assert_eq!(log, "RX: [REDACTED]\r\nOK", "split={split}");
                assert!(!display.contains("DemoPass42"));
                assert!(!display.contains("44 65 6D 6F"));
                assert!(!display.contains("50 61 73 73 34 32"));
                assert!(display.contains("**") || display.contains("[REDACTED]"));
            }
        }
    }

    #[test]
    fn overlapping_and_prefix_secrets_remain_masked() {
        let mut r = SerialRxRedactor::default();
        for s in [b"abc".as_slice(), b"abcd", b"cdef"] {
            r.register_bytes(s);
        }
        let mut col = 0;
        let first = r.redact(b"abc").hex(&mut col);
        let second = r.redact(b"def!").hex(&mut col);
        assert_eq!(first + &second, "** ** ** ** ** ** 21 ");
    }

    #[test]
    fn false_prefix_released_without_losing_binary_bytes() {
        let mut r = SerialRxRedactor::default();
        r.register_bytes(b"DemoPass42");
        let mut col = 0;
        assert_eq!(r.redact(b"Dem").hex(&mut col), "");
        assert_eq!(r.redact(b"\xFF\x00").hex(&mut col), "44 65 6D FF 00 ");
    }

    #[test]
    fn unfinished_prefix_not_released_at_idle_and_masked_on_close() {
        let mut r = SerialRxRedactor::default();
        r.register_bytes(b"DemoPass42");
        let mut col = 0;
        assert_eq!(r.redact(b"Demo").hex(&mut col), "");
        assert_eq!(r.redact(b"").text("utf8"), "");
        assert_eq!(r.tail.len(), 4);
        let finished = r.finish();
        assert_eq!(finished.hex(&mut col), "** ** ** ** ");
        assert_eq!(finished.text("utf8"), "[REDACTED]");
        assert!(r.finish().is_empty());
        drop(r);
        col = 0;
        assert_eq!(
            SerialRxRedactor::default().redact(b"Demo").hex(&mut col),
            "44 65 6D 6F "
        );
    }

    #[test]
    fn overlapping_masks_are_partition_invariant() {
        let data = b"Xabcdef!abcX\x00\xffYabcdef!";
        let expected = "58 ** ** ** ** ** ** 21 ** ** ** 58 00 FF 59 ** ** ** ** ** ** 21 ";
        for n in 1..=data.len() {
            let mut r = SerialRxRedactor::default();
            for secret in [b"abc".as_slice(), b"abcd", b"cdef"] {
                r.register_bytes(secret);
            }
            let mut col = 0;
            let mut actual: String = data.chunks(n).map(|b| r.redact(b).hex(&mut col)).collect();
            actual.push_str(&r.finish().hex(&mut col));
            // Line breaks are positional, including masked bytes.
            assert_eq!(
                actual.split_whitespace().collect::<Vec<_>>(),
                expected.split_whitespace().collect::<Vec<_>>(),
                "partition={n}"
            );
        }
    }

    #[test]
    fn encoded_echoes_and_binary_credentials() {
        let secret = "\u{6d4b}\u{8bd5}Pass";
        let (gbk, _, _) = GBK.encode(secret);
        let utf16: Vec<u8> = secret.encode_utf16().flat_map(u16::to_le_bytes).collect();
        for (raw, encoding) in [
            (secret.as_bytes(), "utf8"),
            (gbk.as_ref(), "gbk"),
            (&utf16, "utf16le"),
        ] {
            for split in 1..raw.len() {
                let mut r = SerialRxRedactor::default();
                r.register_text(secret);
                let mut col = 0;
                assert_eq!(r.redact(&raw[..split]).hex(&mut col), "");
                let safe = r.redact(&raw[split..]);
                assert_eq!(safe.text(encoding), "[REDACTED]");
                assert_eq!(safe.hex(&mut col).split_whitespace().count(), raw.len());
            }
        }
        let mut r = SerialRxRedactor::default();
        r.register_bytes(&[0x00, 0xff, 0x80]);
        let safe = r.redact(&[0x01, 0x00, 0xff, 0x80, 0x02]);
        assert_eq!(safe.hex(&mut 0), "01 ** ** ** 02 ");
    }
}
