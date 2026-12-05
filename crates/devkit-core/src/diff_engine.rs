use serde::{Deserialize, Serialize};
use similar::{ChangeTag, TextDiff};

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
}
