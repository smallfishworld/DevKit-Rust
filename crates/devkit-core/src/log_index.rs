use crate::codec::decode_bytes;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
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

#[derive(Debug, Clone, Copy)]
pub struct FilterOptions {
    pub is_regex: bool,
    pub case_sensitive: bool,
    pub whole_word: bool,
    pub invert: bool,
    pub max_matches: usize,
}

impl Default for FilterOptions {
    fn default() -> Self {
        Self {
            is_regex: false,
            case_sensitive: false,
            whole_word: false,
            invert: false,
            max_matches: DEFAULT_MAX_MATCHES,
        }
    }
}

enum TermMatcher {
    Substring(String),
    Regex(Regex),
}

impl TermMatcher {
    fn matches(&self, line: &str, lower_line: Option<&str>) -> bool {
        match self {
            Self::Substring(needle) => {
                if let Some(low) = lower_line {
                    low.contains(needle.as_str())
                } else {
                    line.contains(needle.as_str())
                }
            }
            Self::Regex(re) => re.is_match(line),
        }
    }
}

struct BoolTerm {
    negated: bool,
    matcher: TermMatcher,
}

enum CompiledQuery {
    MatchAll,
    Regex(Regex),
    Boolean {
        branches: Vec<Vec<BoolTerm>>,
        need_lower: bool,
    },
}

impl CompiledQuery {
    fn compile(query: &str, opts: FilterOptions) -> anyhow::Result<Self> {
        let q = query.trim();
        if q.is_empty() {
            return Ok(Self::MatchAll);
        }
        if opts.is_regex {
            let core = if opts.whole_word {
                format!(r"\b(?:{q})\b")
            } else {
                q.to_string()
            };
            let pat = if opts.case_sensitive {
                core
            } else {
                format!("(?i){core}")
            };
            return Ok(Self::Regex(Regex::new(&pat)?));
        }

        let or_branches = split_outside_quotes_or(q);
        let mut branches = Vec::new();
        let mut need_lower = false;

        for branch in or_branches {
            let tokens = tokenize_branch(&branch);
            let mut terms = Vec::new();
            let mut next_neg = false;
            for tok in tokens {
                let upper = tok.to_ascii_uppercase();
                if upper == "AND" || tok == "&&" {
                    continue;
                }
                if upper == "NOT" || tok == "!" {
                    next_neg = !next_neg;
                    continue;
                }
                let mut raw = tok.as_str();
                let mut neg = next_neg;
                next_neg = false;
                if !raw.starts_with('"')
                    && (raw.starts_with('!') || raw.starts_with('-'))
                    && raw.len() > 1
                {
                    neg = !neg;
                    raw = &raw[1..];
                }
                if raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2 {
                    raw = &raw[1..raw.len() - 1];
                }
                if raw.is_empty() {
                    continue;
                }
                let matcher = if opts.whole_word {
                    let escaped = regex::escape(raw);
                    let pat = if opts.case_sensitive {
                        format!(r"\b{escaped}\b")
                    } else {
                        format!(r"(?i)\b{escaped}\b")
                    };
                    TermMatcher::Regex(Regex::new(&pat)?)
                } else if opts.case_sensitive {
                    TermMatcher::Substring(raw.to_string())
                } else {
                    need_lower = true;
                    TermMatcher::Substring(raw.to_lowercase())
                };
                terms.push(BoolTerm {
                    negated: neg,
                    matcher,
                });
            }
            if !terms.is_empty() {
                branches.push(terms);
            }
        }

        if branches.is_empty() {
            Ok(Self::MatchAll)
        } else {
            Ok(Self::Boolean {
                branches,
                need_lower,
            })
        }
    }

    fn matches(&self, line: &str, invert: bool) -> bool {
        let hit = match self {
            Self::MatchAll => true,
            Self::Regex(re) => re.is_match(line),
            Self::Boolean {
                branches,
                need_lower,
            } => {
                let lower_owned = if *need_lower {
                    Some(line.to_lowercase())
                } else {
                    None
                };
                let lower_ref = lower_owned.as_deref();
                branches.iter().any(|terms| {
                    terms.iter().all(|t| {
                        let m = t.matcher.matches(line, lower_ref);
                        if t.negated {
                            !m
                        } else {
                            m
                        }
                    })
                })
            }
        };
        if invert {
            !hit
        } else {
            hit
        }
    }
}

fn split_outside_quotes_or(input: &str) -> Vec<String> {
    let mut branches = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;
    let mut in_quote = false;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            in_quote = !in_quote;
            cur.push(c);
            i += 1;
            continue;
        }
        if !in_quote {
            // 识别空白包围的 `OR` / `||` / `|`
            if c.is_whitespace() {
                let mut j = i;
                while j < chars.len() && chars[j].is_whitespace() {
                    j += 1;
                }
                let rem: String = chars[j..].iter().collect();
                let op_len = if ((rem.len() >= 2 && rem[..2].eq_ignore_ascii_case("OR"))
                    || rem.starts_with("||"))
                    && rem.chars().nth(2).is_some_and(char::is_whitespace)
                {
                    Some(2)
                } else if rem.starts_with('|')
                    && rem.chars().nth(1).is_some_and(char::is_whitespace)
                {
                    Some(1)
                } else {
                    None
                };
                if let Some(len) = op_len {
                    branches.push(std::mem::take(&mut cur));
                    i = j + len;
                    while i < chars.len() && chars[i].is_whitespace() {
                        i += 1;
                    }
                    continue;
                }
            }
        }
        cur.push(c);
        i += 1;
    }
    branches.push(cur);
    branches
}

fn tokenize_branch(branch: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote = false;
    for c in branch.chars() {
        if c == '"' {
            in_quote = !in_quote;
            cur.push(c);
        } else if c.is_whitespace() && !in_quote {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(c);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 采样文件头部 64 KB 自动探测编码（BOM 优先，其次校验 UTF-8 合法性，否则回落 GBK）
pub fn detect_file_encoding(path: &Path) -> String {
    let Ok(mut file) = File::open(path) else {
        return "utf8".into();
    };
    let mut sample = vec![0u8; 64 * 1024];
    let n = file.read(&mut sample).unwrap_or(0);
    let buf = &sample[..n];
    if buf.starts_with(&[0xFF, 0xFE]) {
        return "utf16le".into();
    }
    if buf.starts_with(&[0xFE, 0xFF]) {
        return "utf16be".into();
    }
    if buf.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return "utf8".into();
    }
    if is_valid_utf8_prefix(buf) {
        "utf8".into()
    } else {
        "gbk".into()
    }
}

fn is_valid_utf8_prefix(buf: &[u8]) -> bool {
    match std::str::from_utf8(buf) {
        Ok(_) => true,
        Err(e) => {
            // 如果仅在末尾截断了 1~3 字节的多字节序列，仍视为合法 UTF-8
            e.error_len().is_none() && buf.len().saturating_sub(e.valid_up_to()) <= 3
        }
    }
}

#[derive(Debug, Clone)]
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
        let resolved_enc = if encoding.trim().is_empty() || encoding.eq_ignore_ascii_case("auto") {
            detect_file_encoding(path.as_ref())
        } else {
            encoding.to_string()
        };
        let utf16_mode = match resolved_enc.to_ascii_lowercase().as_str() {
            "utf16le" | "utf-16le" => Utf16Mode::Le,
            "utf16be" | "utf-16be" => Utf16Mode::Be,
            _ => Utf16Mode::None,
        };
        let mut idx = Self {
            path: path.as_ref().to_path_buf(),
            encoding: resolved_enc,
            utf16_mode,
            checkpoints: vec![0],
            line_count: 0,
            indexed_bytes: 0,
        };
        idx.scan_from(0)?;
        Ok(idx)
    }

    pub fn detected_encoding(&self) -> &str {
        &self.encoding
    }

    pub fn total_lines(&self) -> usize {
        self.line_count
    }

    pub fn size(&self) -> u64 {
        self.indexed_bytes
    }

    pub fn refresh(&mut self) -> anyhow::Result<usize> {
        self.refresh_state().map(|(added, _)| added)
    }

    /// 增量刷新索引；若文件被截断或轮转则自动重扫并返回 `truncated = true`
    pub fn refresh_state(&mut self) -> anyhow::Result<(usize, bool)> {
        let len = std::fs::metadata(&self.path)?.len();
        if len < self.indexed_bytes {
            self.checkpoints.clear();
            self.checkpoints.push(0);
            self.line_count = 0;
            self.indexed_bytes = 0;
            self.scan_from(0)?;
            return Ok((self.line_count, true));
        }
        if len == self.indexed_bytes {
            return Ok((0, false));
        }
        let prev = self.line_count;
        self.scan_from(self.indexed_bytes)?;
        Ok((self.line_count.saturating_sub(prev), false))
    }

    fn scan_from(&mut self, start_offset: u64) -> anyhow::Result<()> {
        let mut file = File::open(&self.path)?;
        let len = file.metadata()?.len();
        if len <= start_offset {
            return Ok(());
        }
        // 如果之前最后一行没有换行符，追加新内容时该行会延续，避免行号重复 +1
        if start_offset > 0 && self.line_count > 0 {
            let step = if self.utf16_mode == Utf16Mode::None { 1u64 } else { 2u64 };
            if start_offset >= step {
                file.seek(SeekFrom::Start(start_offset - step))?;
                let mut tail = [0u8; 2];
                let _ = file.read_exact(&mut tail[..step as usize]);
                let prev_ended_lf = match self.utf16_mode {
                    Utf16Mode::None => tail[0] == b'\n',
                    Utf16Mode::Le => tail[0] == 0x0a && tail[1] == 0x00,
                    Utf16Mode::Be => tail[0] == 0x00 && tail[1] == 0x0a,
                };
                if !prev_ended_lf {
                    self.line_count = self.line_count.saturating_sub(1);
                }
            }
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
        let mut file = File::open(&self.path)?;
        self.read_slice_with_file(&mut file, start_line, count)
    }

    fn read_slice_with_file(
        &self,
        file: &mut File,
        start_line: usize,
        count: usize,
    ) -> anyhow::Result<Vec<LogLineItem>> {
        if count == 0 || start_line >= self.line_count {
            return Ok(Vec::new());
        }
        let cp_idx = (start_line / INDEX_STRIDE).min(self.checkpoints.len().saturating_sub(1));
        let start_off = self.checkpoints[cp_idx];
        let mut cur_line = cp_idx * INDEX_STRIDE;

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
                            text: self.decode_line(trimmed, cur_line == 0),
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
                text: self.decode_line(trimmed, cur_line == 0),
            });
        }
        Ok(items)
    }

    /// 单句柄按稀疏检查点批量读取任意 1-based 行号集合（避免每行重复 open）
    pub fn read_batch(&self, line_nos: &[usize]) -> anyhow::Result<Vec<LogLineItem>> {
        if line_nos.is_empty() || self.line_count == 0 {
            return Ok(Vec::new());
        }
        let mut sorted: Vec<usize> = line_nos
            .iter()
            .copied()
            .filter(|&ln| ln >= 1 && ln <= self.line_count)
            .collect();
        sorted.sort_unstable();
        sorted.dedup();
        if sorted.is_empty() {
            return Ok(Vec::new());
        }

        let mut file = File::open(&self.path)?;
        let mut fetched: HashMap<usize, String> = HashMap::with_capacity(sorted.len());

        // 将同一稀疏块（INDEX_STRIDE）内的目标行合并为一次切片读取
        let mut i = 0usize;
        while i < sorted.len() {
            let group_start_zero = sorted[i] - 1;
            let block = group_start_zero / INDEX_STRIDE;
            let mut j = i + 1;
            while j < sorted.len() && (sorted[j] - 1) / INDEX_STRIDE == block {
                j += 1;
            }
            let group_end_zero = sorted[j - 1] - 1;
            let span = group_end_zero - group_start_zero + 1;
            let slice = self.read_slice_with_file(&mut file, group_start_zero, span)?;
            for item in slice {
                fetched.insert(item.line, item.text);
            }
            i = j;
        }

        let mut out = Vec::with_capacity(line_nos.len());
        for &ln in line_nos {
            if let Some(text) = fetched.get(&ln) {
                out.push(LogLineItem {
                    line: ln,
                    text: text.clone(),
                });
            }
        }
        Ok(out)
    }

    /// 单句柄流式过滤：支持布尔组合查询（AND/OR/NOT/引号短语）、正则、区分大小写、全词与反向排除
    pub fn filter_query(
        &self,
        query: &str,
        opts: FilterOptions,
    ) -> anyhow::Result<LogFilterSummary> {
        let compiled = CompiledQuery::compile(query, opts)?;
        let cap = if opts.max_matches == 0 {
            DEFAULT_MAX_MATCHES
        } else {
            opts.max_matches
        };

        let mut file = File::open(&self.path)?;
        let mut chunk = vec![0u8; SCAN_CHUNK];
        let mut raw = Vec::with_capacity(SCAN_CHUNK);
        let mut matches = Vec::new();
        let mut truncated = false;
        let mut cur_line = 0usize;
        let step = if self.utf16_mode == Utf16Mode::None { 1 } else { 2 };

        'scan: loop {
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
                    let trimmed = self.strip_trailing_cr(&raw[line_start..pos]);
                    let text = self.decode_line(trimmed, cur_line == 0);
                    cur_line += 1;
                    if compiled.matches(&text, opts.invert) {
                        if matches.len() >= cap {
                            truncated = true;
                            break 'scan;
                        }
                        matches.push(cur_line);
                    }
                    line_start = pos + step;
                }
                pos += step;
            }
            if line_start > 0 {
                raw.drain(..line_start);
            }
        }

        if !truncated && !raw.is_empty() {
            let trimmed = self.strip_trailing_cr(&raw);
            let text = self.decode_line(trimmed, cur_line == 0);
            cur_line += 1;
            if compiled.matches(&text, opts.invert) {
                if matches.len() >= cap {
                    truncated = true;
                } else {
                    matches.push(cur_line);
                }
            }
        }

        Ok(LogFilterSummary {
            total_matches: matches.len(),
            matches,
            truncated,
        })
    }

    pub fn filter_regex(
        &self,
        pattern: &str,
        case_sensitive: bool,
        max_matches: usize,
    ) -> anyhow::Result<LogFilterSummary> {
        self.filter_query(
            pattern,
            FilterOptions {
                is_regex: true,
                case_sensitive,
                whole_word: false,
                invert: false,
                max_matches,
            },
        )
    }

    fn decode_line(&self, bytes: &[u8], is_first_line: bool) -> String {
        let text = decode_bytes(bytes, &self.encoding);
        if is_first_line {
            text.strip_prefix('\u{feff}').unwrap_or(&text).to_string()
        } else {
            text
        }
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

        // 单句柄批量读取
        let batch = idx.read_batch(&[199, 5, 129]).unwrap();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].line, 199);
        assert_eq!(batch[1].line, 5);
        assert_eq!(batch[2].line, 129);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn supports_boolean_and_or_not_phrase_whole_word_invert_and_auto_gbk() {
        let dir = std::env::temp_dir();
        let path = dir.join("devkit_core_log_bool_test.log");
        {
            let mut f = File::create(&path).unwrap();
            writeln!(f, "[00:00:01.000] ERROR link down on eth0").unwrap();
            writeln!(f, "[00:00:02.000] ERROR debug trace ignored").unwrap();
            writeln!(f, "[00:00:03.000] WARN timeout on uart1").unwrap();
            writeln!(f, "[00:00:04.000] INFO system ready").unwrap();
        }
        let idx = IndexedLogFile::open(&path, "auto").unwrap();
        assert_eq!(idx.detected_encoding(), "utf8");

        let r1 = idx
            .filter_query(r#""link down" AND ERROR OR WARN"#, FilterOptions::default())
            .unwrap();
        assert_eq!(r1.matches, vec![1, 3]);

        let r2 = idx
            .filter_query("ERROR -debug", FilterOptions::default())
            .unwrap();
        assert_eq!(r2.matches, vec![1]);

        let r3 = idx
            .filter_query(
                "err",
                FilterOptions {
                    whole_word: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(r3.matches.is_empty());

        let r4 = idx
            .filter_query(
                "ERROR",
                FilterOptions {
                    invert: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(r4.matches, vec![3, 4]);
        let _ = std::fs::remove_file(&path);

        // 自动识别 GBK 中文日志
        let gbk_path = dir.join("devkit_core_log_gbk_test.log");
        let (encoded, _, _) = encoding_rs::GBK.encode("串口初始化成功\r\n超时重试\r\n");
        std::fs::write(&gbk_path, encoded.as_ref()).unwrap();
        let gbk_idx = IndexedLogFile::open(&gbk_path, "auto").unwrap();
        assert_eq!(gbk_idx.detected_encoding(), "gbk");
        let lines = gbk_idx.read_slice(0, 2).unwrap();
        assert_eq!(lines[0].text, "串口初始化成功");
        assert_eq!(lines[1].text, "超时重试");
        let _ = std::fs::remove_file(&gbk_path);
    }

    #[test]
    fn refresh_handles_tail_append_and_file_truncation() {
        let dir = std::env::temp_dir();
        let path = dir.join("devkit_core_log_tail_test.log");
        std::fs::write(&path, "first\nsecond\n").unwrap();
        let mut idx = IndexedLogFile::open(&path, "utf8").unwrap();
        assert_eq!(idx.total_lines(), 2);

        {
            let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(f, "third").unwrap();
        }
        let (added, truncated) = idx.refresh_state().unwrap();
        assert_eq!(added, 1);
        assert!(!truncated);
        assert_eq!(idx.total_lines(), 3);

        // 截断日志并重写 1 行
        std::fs::write(&path, "reset\n").unwrap();
        let (lines_after, truncated2) = idx.refresh_state().unwrap();
        assert!(truncated2);
        assert_eq!(lines_after, 1);
        assert_eq!(idx.total_lines(), 1);
        let _ = std::fs::remove_file(&path);
    }
}
