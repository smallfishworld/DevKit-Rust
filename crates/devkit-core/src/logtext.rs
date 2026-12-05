use regex::Regex;
use std::sync::OnceLock;

fn csi_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").unwrap())
}

fn osc_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\x1b\].*?(?:\x07|\x1b\\)").unwrap())
}

fn charset_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\x1b\([~\x40-\x7e]").unwrap())
}

fn cr_norm_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\r+\n?").unwrap())
}

fn multi_nl_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").unwrap())
}

pub fn strip_ansi(text: &str) -> String {
    let s1 = csi_re().replace_all(text, "");
    let s2 = osc_re().replace_all(&s1, "");
    let s3 = charset_re().replace_all(&s2, "");
    s3.replace('\x1b', "")
}

pub fn normalize_lines(text: &str) -> String {
    let s1 = cr_norm_re().replace_all(text, "\n");
    multi_nl_re().replace_all(&s1, "\n\n").into_owned()
}

pub fn clean_log_body(text: &str) -> String {
    normalize_lines(&strip_ansi(text))
}

pub fn split_terminal_lines(raw: &str) -> (Vec<String>, String) {
    let Some(cut) = raw.rfind('\n') else {
        return (Vec::new(), raw.to_string());
    };
    let head = &raw[..cut];
    let lines = head
        .split('\n')
        .map(|seg| seg.trim_end_matches('\r').to_string())
        .collect();
    (lines, raw[cut + 1..].to_string())
}

pub fn tx_audit_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let code = ch as u32;
        if code >= 0x20 && code != 0x7f {
            out.push(ch);
            continue;
        }
        match ch {
            '\r' => out.push_str("<CR>"),
            '\n' => out.push_str("<LF>"),
            '\t' => out.push_str("<TAB>"),
            _ => out.push_str(&format!("<{:02X}>", code)),
        }
    }
    out
}

pub fn has_bare_cr(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' {
            while i < bytes.len() && bytes[i] == b'\r' {
                i += 1;
            }
            if i < bytes.len() && bytes[i] != b'\n' {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_ansi_and_normalizes_crlf() {
        assert_eq!(clean_log_body("\x1b[32mOK\x1b[0m\r\r\n\r\n\r\nend"), "OK\n\nend");
    }

    #[test]
    fn splits_lines_with_carry_for_embedded_cr_cr_lf() {
        let (lines, carry) = split_terminal_lines("a\r\r\nb\r\nprompt> ");
        assert_eq!(lines, vec!["a", "b"]);
        assert_eq!(carry, "prompt> ");
    }

    #[test]
    fn formats_tx_audit_line_and_detects_bare_cr() {
        assert_eq!(tx_audit_line("reboot\r\n\x03"), "reboot<CR><LF><03>");
        assert!(!has_bare_cr("line1\r\r\nline2\r"));
        assert!(has_bare_cr("progress 10%\rprogress 20%"));
    }
}
