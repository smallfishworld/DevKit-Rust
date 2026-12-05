use crate::codec::decode_bytes;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

pub const INDEX_STRIDE: usize = 64;
const SCAN_CHUNK: usize = 256 * 1024;
pub const DEFAULT_MAX_MATCHES: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Utf16Mode {
    None,
    Le,
    Be,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogLineItem {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogFilterSummary {
    pub matches: Vec<usize>,
    pub total_matches: usize,
    pub truncated: bool,
}

pub struct IndexedLogFile {
    pub path: PathBuf,
    pub encoding: String,
    utf16_mode: Utf16Mode,
    checkpoints: Vec<u64>,
    line_count: usize,
    indexed_bytes: u64,
}

impl IndexedLogFile {
    pub fn open(path: impl AsRef<Path>, encoding: &str) -> anyhow::Result<Self> {
        let utf16_mode = match encoding.to_ascii_lowercase().as_str() {
            "utf16le" | "utf-16le" => Utf16Mode::Le,
            "utf16be" | "utf-16be" => Utf16Mode::Be,
            _ => Utf16Mode::None,
        };
        let mut idx = Self {
            path: path.as_ref().to_path_buf(),
            encoding: encoding.to_string(),
            utf16_mode,
            checkpoints: vec![0],
            line_count: 0,
            indexed_bytes: 0,
        };
        idx.scan_from(0)?;
        Ok(idx)
    }

    pub fn total_lines(&self) -> usize {
        self.line_count
    }

    pub fn size(&self) -> u64 {
        self.indexed_bytes
    }

    pub fn refresh(&mut self) -> anyhow::Result<usize> {
        let prev = self.line_count;
        self.scan_from(self.indexed_bytes)?;
        Ok(self.line_count.saturating_sub(prev))
    }

    fn scan_from(&mut self, start_offset: u64) -> anyhow::Result<()> {
        let mut file = File::open(&self.path)?;
        let len = file.metadata()?.len();
        if len <= start_offset {
            return Ok(());
        }
        file.seek(SeekFrom::Start(start_offset))?;
        let mut buf = vec![0u8; SCAN_CHUNK];
        let mut offset = start_offset;
        let mut ended_with_lf = start_offset == 0;

        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            match self.utf16_mode {
                Utf16Mode::None => {
                    for (i, &b) in buf[..n].iter().enumerate() {
                        if b == b'\n' {
                            self.line_count += 1;
                            let next_off = offset + (i as u64) + 1;
                            if self.line_count.is_multiple_of(INDEX_STRIDE) {
                                self.checkpoints.push(next_off);
                            }
                            ended_with_lf = i + 1 == n;
                        } else {
                            ended_with_lf = false;
                        }
                    }
                }
                Utf16Mode::Le | Utf16Mode::Be => {
                    let mut i = 0;
                    while i + 1 < n {
                        let is_lf = match self.utf16_mode {
                            Utf16Mode::Le => buf[i] == 0x0a && buf[i + 1] == 0x00,
                            Utf16Mode::Be => buf[i] == 0x00 && buf[i + 1] == 0x0a,
                            Utf16Mode::None => false,
                        };
                        if is_lf {
                            self.line_count += 1;
                            let next_off = offset + (i as u64) + 2;
                            if self.line_count.is_multiple_of(INDEX_STRIDE) {
                                self.checkpoints.push(next_off);
                            }
                            ended_with_lf = i + 2 == n;
                        } else {
                            ended_with_lf = false;
                        }
                        i += 2;
                    }
                }
            }
            offset += n as u64;
        }
        if offset > start_offset && !ended_with_lf {
            self.line_count += 1;
        }
        self.indexed_bytes = offset;
        Ok(())
    }

    pub fn read_slice(&self, start_line: usize, count: usize) -> anyhow::Result<Vec<LogLineItem>> {
        if count == 0 || start_line >= self.line_count {
            return Ok(Vec::new());
        }
        let cp_idx = (start_line / INDEX_STRIDE).min(self.checkpoints.len().saturating_sub(1));
        let start_off = self.checkpoints[cp_idx];
        let mut cur_line = cp_idx * INDEX_STRIDE;

        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(start_off))?;
        let mut raw = Vec::new();
        let mut chunk = vec![0u8; SCAN_CHUNK];
        let mut items = Vec::with_capacity(count.min(1024));
        let target_end = (start_line + count).min(self.line_count);

        let step = if self.utf16_mode == Utf16Mode::None { 1 } else { 2 };
        loop {
            let n = file.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            let mut pos = 0;
            let mut line_start = 0;
            while pos + step <= raw.len() {
                let is_lf = match self.utf16_mode {
                    Utf16Mode::None => raw[pos] == b'\n',
                    Utf16Mode::Le => raw[pos] == 0x0a && raw[pos + 1] == 0x00,
                    Utf16Mode::Be => raw[pos] == 0x00 && raw[pos + 1] == 0x0a,
                };
                if is_lf {
                    if cur_line >= start_line && cur_line < target_end {
                        let trimmed = self.strip_trailing_cr(&raw[line_start..pos]);
                        items.push(LogLineItem {
                            line: cur_line + 1,
                            text: decode_bytes(trimmed, &self.encoding),
                        });
                    }
                    cur_line += 1;
                    line_start = pos + step;
                    if cur_line >= target_end {
                        return Ok(items);
                    }
                }
                pos += step;
            }
            if line_start > 0 {
                raw.drain(..line_start);
            }
        }

        if !raw.is_empty() && cur_line >= start_line && cur_line < target_end {
            let trimmed = self.strip_trailing_cr(&raw);
            items.push(LogLineItem {
                line: cur_line + 1,
                text: decode_bytes(trimmed, &self.encoding),
            });
        }
        Ok(items)
    }

    pub fn filter_regex(
        &self,
        pattern: &str,
        case_sensitive: bool,
        max_matches: usize,
    ) -> anyhow::Result<LogFilterSummary> {
        let pat = if case_sensitive {
            pattern.to_string()
        } else {
            format!("(?i){}", pattern)
        };
        let re = Regex::new(&pat)?;
        let cap = if max_matches == 0 {
            DEFAULT_MAX_MATCHES
        } else {
            max_matches
        };

        let mut matches = Vec::new();
        let mut truncated = false;
        let page = 4096usize;
        let mut cursor = 0usize;
        while cursor < self.line_count {
            let slice = self.read_slice(cursor, page)?;
            if slice.is_empty() {
                break;
            }
            for item in slice {
                if re.is_match(&item.text) {
                    if matches.len() >= cap {
                        truncated = true;
                        break;
                    }
                    matches.push(item.line);
                }
            }
            if truncated {
                break;
            }
            cursor += page;
        }
        Ok(LogFilterSummary {
            total_matches: matches.len(),
            matches,
            truncated,
        })
    }

    fn strip_trailing_cr<'a>(&self, slice: &'a [u8]) -> &'a [u8] {
        let mut end = slice.len();
        match self.utf16_mode {
            Utf16Mode::None => {
                while end > 0 && slice[end - 1] == b'\r' {
                    end -= 1;
                }
            }
            Utf16Mode::Le => {
                while end >= 2 && slice[end - 2] == 0x0d && slice[end - 1] == 0x00 {
                    end -= 2;
                }
            }
            Utf16Mode::Be => {
                while end >= 2 && slice[end - 2] == 0x00 && slice[end - 1] == 0x0d {
                    end -= 2;
                }
            }
        }
        &slice[..end]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn indexes_embedded_cr_cr_lf_and_filters_regex() {
        let dir = std::env::temp_dir();
        let path = dir.join("devkit_core_log_index_test.log");
        {
            let mut f = File::create(&path).unwrap();
            for i in 0..200 {
                writeln!(f, "line-{i}\r\r").unwrap();
            }
        }
        let idx = IndexedLogFile::open(&path, "utf8").unwrap();
        assert_eq!(idx.total_lines(), 200);
        let slice = idx.read_slice(128, 3).unwrap();
        assert_eq!(slice.len(), 3);
        assert_eq!(slice[0].line, 129);
        assert_eq!(slice[0].text, "line-128");

        let filtered = idx.filter_regex(r"line-19\d", true, 50).unwrap();
        assert_eq!(filtered.total_matches, 10);
        assert!(!filtered.truncated);
        let _ = std::fs::remove_file(&path);
    }
}
