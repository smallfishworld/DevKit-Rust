use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};
use std::collections::BTreeMap;
use std::path::Path;

pub const DEFAULT_MAX_DIFF_ROWS: usize = 8_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDiffRow {
    pub tag: String,
    pub left_line: Option<usize>,
    pub right_line: Option<usize>,
    pub left: String,
    pub right: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDiffSummary {
    pub rows: Vec<TextDiffRow>,
    pub total_rows: usize,
    pub truncated: bool,
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
}

pub fn diff_text(left: &str, right: &str, max_rows: usize) -> TextDiffSummary {
    let diff = TextDiff::from_lines(left, right);
    let mut rows = Vec::new();
    let mut total_rows = 0usize;
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut unchanged = 0usize;
    let mut left_no = 1usize;
    let mut right_no = 1usize;

    for change in diff.iter_all_changes() {
        total_rows += 1;
        let text = change.value().trim_end_matches(&['\r', '\n'][..]).to_string();
        match change.tag() {
            ChangeTag::Equal => {
                unchanged += 1;
                if rows.len() < max_rows {
                    rows.push(TextDiffRow {
                        tag: "equal".into(),
                        left_line: Some(left_no),
                        right_line: Some(right_no),
                        left: text.clone(),
                        right: text,
                    });
                }
                left_no += 1;
                right_no += 1;
            }
            ChangeTag::Delete => {
                removed += 1;
                if rows.len() < max_rows {
                    rows.push(TextDiffRow {
                        tag: "delete".into(),
                        left_line: Some(left_no),
                        right_line: None,
                        left: text,
                        right: String::new(),
                    });
                }
                left_no += 1;
            }
            ChangeTag::Insert => {
                added += 1;
                if rows.len() < max_rows {
                    rows.push(TextDiffRow {
                        tag: "insert".into(),
                        left_line: None,
                        right_line: Some(right_no),
                        left: String::new(),
                        right: text,
                    });
                }
                right_no += 1;
            }
        }
    }

    TextDiffSummary {
        truncated: total_rows > max_rows,
        rows,
        total_rows,
        added,
        removed,
        unchanged,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HexDiffRow {
    pub offset: usize,
    pub left: Vec<u8>,
    pub right: Vec<u8>,
    pub same: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HexDiffSummary {
    pub rows: Vec<HexDiffRow>,
    pub total_rows: usize,
    pub diff_rows: usize,
    pub truncated: bool,
}

pub fn diff_hex(left: &[u8], right: &[u8], max_rows: usize) -> HexDiffSummary {
    let max_len = left.len().max(right.len());
    let total_rows = max_len.div_ceil(16);
    let mut rows = Vec::new();
    let mut diff_rows = 0usize;

    for row_idx in 0..total_rows {
        let start = row_idx * 16;
        let l = if start < left.len() {
            left[start..(start + 16).min(left.len())].to_vec()
        } else {
            Vec::new()
        };
        let r = if start < right.len() {
            right[start..(start + 16).min(right.len())].to_vec()
        } else {
            Vec::new()
        };
        let same = l == r;
        if !same {
            diff_rows += 1;
        }
        if rows.len() < max_rows {
            rows.push(HexDiffRow {
                offset: start,
                left: l,
                right: r,
                same,
            });
        }
    }

    HexDiffSummary {
        truncated: total_rows > max_rows,
        rows,
        total_rows,
        diff_rows,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderDiffEntry {
    pub rel_path: String,
    pub status: String,
    pub left_size: Option<u64>,
    pub right_size: Option<u64>,
}

fn collect_files(root: &Path, cur: &Path, out: &mut BTreeMap<String, u64>) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(cur)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            collect_files(root, &path, out)?;
        } else if meta.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                let key = rel.to_string_lossy().replace('\\', "/");
                out.insert(key, meta.len());
            }
        }
    }
    Ok(())
}

pub fn diff_folders(left_dir: &Path, right_dir: &Path) -> anyhow::Result<Vec<FolderDiffEntry>> {
    let mut left_map = BTreeMap::new();
    let mut right_map = BTreeMap::new();
    collect_files(left_dir, left_dir, &mut left_map)?;
    collect_files(right_dir, right_dir, &mut right_map)?;

    let mut all_keys: Vec<String> = left_map
        .keys()
        .chain(right_map.keys())
        .cloned()
        .collect();
    all_keys.sort();
    all_keys.dedup();

    let mut entries = Vec::with_capacity(all_keys.len());
    for key in all_keys {
        let ls = left_map.get(&key).copied();
        let rs = right_map.get(&key).copied();
        let status = match (ls, rs) {
            (Some(_), None) => "left-only",
            (None, Some(_)) => "right-only",
            (Some(a), Some(b)) if a != b => "modified",
            (Some(_), Some(_)) => {
                let lb = std::fs::read(left_dir.join(&key))?;
                let rb = std::fs::read(right_dir.join(&key))?;
                if lb == rb { "equal" } else { "modified" }
            }
            (None, None) => "equal",
        };
        entries.push(FolderDiffEntry {
            rel_path: key,
            status: status.into(),
            left_size: ls,
            right_size: rs,
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_text_diff_and_truncates_at_limit() {
        let res = diff_text("a\nb\nc\n", "a\nx\nc\nd\n", 2);
        assert_eq!(res.added, 2);
        assert_eq!(res.removed, 1);
        assert_eq!(res.unchanged, 2);
        assert!(res.truncated);
        assert_eq!(res.rows.len(), 2);
    }

    #[test]
    fn computes_hex_diff_rows() {
        let res = diff_hex(&[0u8; 32], &[1u8; 16], 10);
        assert_eq!(res.total_rows, 2);
        assert_eq!(res.diff_rows, 2);
        assert!(!res.truncated);
    }
}
