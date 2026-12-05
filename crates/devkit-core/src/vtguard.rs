use serde::{Deserialize, Serialize};

const MAX_CARRY: usize = 64;
const SCREEN_CLEAR: &str = "\x1b[2J\x1b[H";

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VtGuardStats {
    pub erase_scrollback: usize,
    pub hard_reset: usize,
    pub alt_screen: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VtGuardResult {
    pub out: String,
    pub stats: VtGuardStats,
}

#[derive(Debug, Default)]
pub struct VtGuard {
    carry: String,
}

impl VtGuard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.carry.clear();
    }

    pub fn push(&mut self, chunk: &str) -> VtGuardResult {
        let mut combined = String::with_capacity(self.carry.len() + chunk.len());
        combined.push_str(&self.carry);
        combined.push_str(chunk);
        self.carry.clear();

        let tail = pending_tail(&combined);
        let body_len = combined.len() - tail.len();
        self.carry.push_str(tail);

        let body = &combined[..body_len];
        neutralize(body)
    }
}

fn pending_tail(text: &str) -> &str {
    let Some(esc) = text.rfind('\x1b') else {
        return "";
    };
    let tail = &text[esc..];
    if tail.len() > MAX_CARRY {
        return "";
    }
    let bytes = tail.as_bytes();
    if bytes.len() == 1 {
        return tail;
    }
    if bytes[1] != b'[' {
        return "";
    }
    for &b in &bytes[2..] {
        if (0x40..=0x7e).contains(&b) {
            return "";
        }
    }
    tail
}

fn neutralize(input: &str) -> VtGuardResult {
    let mut stats = VtGuardStats::default();
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            // ESC c -> RIS hard reset -> downgrade to screen clear + cursor home
            if i + 1 < bytes.len() && bytes[i + 1] == b'c' {
                stats.hard_reset += 1;
                out.push_str(SCREEN_CLEAR);
                i += 2;
                continue;
            }
            // CSI sequences: ESC [ ...
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                if j < bytes.len() {
                    let params = &input[i + 2..j];
                    let final_byte = bytes[j];
                    if final_byte == b'J' && params == "3" {
                        stats.erase_scrollback += 1;
                        i = j + 1;
                        continue;
                    }
                    if final_byte == b'h' && params.starts_with('?') {
                        let has_alt = params[1..]
                            .split(';')
                            .filter_map(|p| p.parse::<u32>().ok())
                            .any(|m| matches!(m, 1049 | 1047 | 47));
                        if has_alt {
                            stats.alt_screen += 1;
                        }
                    }
                    out.push_str(&input[i..=j]);
                    i = j + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    VtGuardResult { out, stats }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutralizes_ed3_and_downgrades_ris() {
        let mut guard = VtGuard::new();
        let res = guard.push("hello\x1b[3Jworld\x1bc!");
        assert_eq!(res.out, "helloworld\x1b[2J\x1b[H!");
        assert_eq!(res.stats.erase_scrollback, 1);
        assert_eq!(res.stats.hard_reset, 1);
        assert_eq!(res.stats.alt_screen, 0);
    }

    #[test]
    fn detects_alt_screen_without_rewriting_and_handles_split_chunks() {
        let mut guard = VtGuard::new();
        let r1 = guard.push("boot\x1b[?1004;");
        assert_eq!(r1.out, "boot");
        assert_eq!(r1.stats.alt_screen, 0);

        let r2 = guard.push("1049hready");
        assert_eq!(r2.out, "\x1b[?1004;1049hready");
        assert_eq!(r2.stats.alt_screen, 1);
    }
}
