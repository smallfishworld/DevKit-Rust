use serde::{Deserialize, Serialize};
use serde_json::Value;

const IAC: u8 = 0xFF;
const DONT: u8 = 0xFE;
const DO: u8 = 0xFD;
const WONT: u8 = 0xFC;
const WILL: u8 = 0xFB;
const SB: u8 = 0xFA;
const SE: u8 = 0xF0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TelnetEvent {
    Command { cmd: u8, option: Option<u8> },
    Subnegotiation { option: u8, payload: Vec<u8> },
}

#[derive(Debug, Default)]
pub struct TelnetIacFilter {
    state: IacState,
    sb_option: u8,
    sb_buf: Vec<u8>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum IacState {
    #[default]
    Data,
    Iac,
    Opt(u8),
    SbStart,
    SbData,
    SbIac,
}

impl TelnetIacFilter {
    pub fn new() -> Self {
        Self::default()
    }

    /// 过滤 Telnet IAC 协商与转义序列，返回可安全透传至串口的净负载与识别出的控制事件
    pub fn feed(&mut self, chunk: &[u8]) -> (Vec<u8>, Vec<TelnetEvent>) {
        let mut out = Vec::with_capacity(chunk.len());
        let mut events = Vec::new();

        for &b in chunk {
            match self.state {
                IacState::Data => {
                    if b == IAC {
                        self.state = IacState::Iac;
                    } else {
                        out.push(b);
                    }
                }
                IacState::Iac => match b {
                    IAC => {
                        out.push(IAC);
                        self.state = IacState::Data;
                    }
                    WILL | WONT | DO | DONT => {
                        self.state = IacState::Opt(b);
                    }
                    SB => {
                        self.sb_buf.clear();
                        self.state = IacState::SbStart;
                    }
                    other => {
                        events.push(TelnetEvent::Command {
                            cmd: other,
                            option: None,
                        });
                        self.state = IacState::Data;
                    }
                },
                IacState::Opt(cmd) => {
                    events.push(TelnetEvent::Command {
                        cmd,
                        option: Some(b),
                    });
                    self.state = IacState::Data;
                }
                IacState::SbStart => {
                    self.sb_option = b;
                    self.state = IacState::SbData;
                }
                IacState::SbData => {
                    if b == IAC {
                        self.state = IacState::SbIac;
                    } else if self.sb_buf.len() < 4096 {
                        self.sb_buf.push(b);
                    }
                }
                IacState::SbIac => {
                    if b == SE {
                        events.push(TelnetEvent::Subnegotiation {
                            option: self.sb_option,
                            payload: std::mem::take(&mut self.sb_buf),
                        });
                        self.state = IacState::Data;
                    } else if b == IAC {
                        if self.sb_buf.len() < 4096 {
                            self.sb_buf.push(IAC);
                        }
                        self.state = IacState::SbData;
                    } else {
                        self.state = IacState::Data;
                    }
                }
            }
        }
        (out, events)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BridgeRpcCommand {
    pub cmd: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, Value>,
}

pub fn pack_json_line(cmd: &str, extra: serde_json::Map<String, Value>) -> Vec<u8> {
    let payload = BridgeRpcCommand {
        cmd: cmd.to_string(),
        extra,
    };
    let mut s = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    s.push('\n');
    s.into_bytes()
}

pub fn split_json_lines(buf: &mut Vec<u8>) -> Vec<String> {
    let mut lines = Vec::new();
    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        let raw: Vec<u8> = buf.drain(..=pos).collect();
        let trimmed = raw
            .strip_suffix(b"\n")
            .unwrap_or(&raw)
            .strip_suffix(b"\r")
            .unwrap_or(&raw[..raw.len().saturating_sub(1)]);
        lines.push(String::from_utf8_lossy(trimmed).into_owned());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_telnet_iac_and_unescapes_double_iac() {
        let mut f = TelnetIacFilter::new();
        let input = [
            b'A', IAC, WILL, 0x01, IAC, SB, 0x2C, 0x01, 0x02, IAC, SE, IAC, IAC, b'B',
        ];
        let (data, events) = f.feed(&input);
        assert_eq!(data, vec![b'A', IAC, b'B']);
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            TelnetEvent::Command {
                cmd: WILL,
                option: Some(0x01)
            }
        );
        assert_eq!(
            events[1],
            TelnetEvent::Subnegotiation {
                option: 0x2C,
                payload: vec![0x01, 0x02]
            }
        );
    }

    #[test]
    fn packs_and_splits_json_line_commands() {
        let mut extra = serde_json::Map::new();
        extra.insert("channel".into(), Value::from(1));
        let mut buf = pack_json_line("start", extra);
        buf.extend_from_slice(b"{\"cmd\":\"status\"");
        let lines = split_json_lines(&mut buf);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].contains("\"start\""));
        assert_eq!(buf, b"{\"cmd\":\"status\"");
    }
}
