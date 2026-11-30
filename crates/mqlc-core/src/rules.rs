//! General rules: answering conventions appended to the system prompt that
//! name no database, collection or field (experiment F2, ADR 0018).

use serde::{Deserialize, Serialize};

/// Which rules follow the official system prompt; recorded in run manifests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Rules {
    /// Conventions drawn from the Claude Haiku 5.5 baseline's wrong answers
    /// on train (#24).
    General,
}

impl Rules {
    /// The text appended to the system prompt, after a blank line.
    pub fn text(self) -> &'static str {
        match self {
            Self::General => GENERAL,
        }
    }
}

const GENERAL: &str = "\
# ANSWERING CONVENTIONS

Follow these conventions unless the request says otherwise:
- Superlatives: when the request asks for the single item with the most, highest, lowest, first or last value, `$sort` on that value and `$limit: 1`; do not return the tied items or a ranked list. For a top N, `$limit: N`.
- Values named in the request: match them with equality, written exactly as the schema description shows the stored values. Do not use regular expressions, case-insensitive matching, or a list of related values unless the request asks for a partial match (contains, starts with, like).
- Percentages are part / whole * 100. A ratio, rate or proportion that the request does not call a percentage is part / whole.
- \"The difference between A and B\" is A - B, in the order the request names them.
- Never round a computed number.
- Return one row per answer item, with each requested value as a top-level field: do not collect result rows into arrays with `$push` or `$addToSet`, and do not leave values inside a compound `_id`. A field stored as an array is returned as stored.
- Dates stored as strings: compare them as strings in the stored format, with a range for a year or month (`$gte` the first day, `$lt` the first day of the next period), not a regular expression.";
