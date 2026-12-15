//! The vote between a sample's candidates (ADR 0017): candidates whose
//! delivered results are the same form a group, and the largest group's
//! best candidate is the answer.

use std::cmp::{Ordering, Reverse};

use mongodb::bson::{Bson, Document};

use crate::engine::{Answer, RepairKind};

/// The tolerance of the official `compare_fuzzy`, which scores Soft-EX.
const RTOL: f64 = 0.01;
const ATOL: f64 = 0.01;

/// How a sample's candidates voted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vote {
    /// Each candidate's group, numbered in order of first appearance; `None`
    /// for a candidate whose delivered query did not run.
    pub groups: Vec<Option<u32>>,
    /// The candidate the vote picked.
    pub chosen: usize,
}

/// Groups `answers` by their delivered rows and picks, in order of
/// preference: a candidate of the largest group, one that passes the static
/// check, one no value correction was triggered for, one with rows, and the
/// lowest index. A candidate that did not run is in no group, so it is
/// picked only when none ran.
pub fn vote(answers: &[Answer]) -> Vote {
    // The first member's table stands for its group.
    let mut representatives: Vec<Table> = Vec::new();
    let groups: Vec<Option<u32>> = answers
        .iter()
        .map(|answer| {
            let table = Table::of(answer.delivered_rows().as_ref().ok()?);
            let group = match representatives.iter().position(|r| r.same_as(&table)) {
                Some(group) => group,
                None => {
                    representatives.push(table);
                    representatives.len() - 1
                }
            };
            Some(group as u32)
        })
        .collect();
    let size =
        |group: Option<u32>| group.map_or(0, |g| groups.iter().filter(|x| **x == Some(g)).count());
    let chosen = (0..answers.len())
        .min_by_key(|&i| {
            let answer = &answers[i];
            let corrected = answer
                .repairs
                .iter()
                .any(|r| r.kind == RepairKind::ValueCorrection);
            let empty = answer.delivered_rows().as_ref().map_or(true, Vec::is_empty);
            (
                Reverse(size(groups[i])),
                !answer.check_problems.is_empty(),
                corrected,
                empty,
                i,
            )
        })
        .unwrap_or(0);
    Vote { groups, chosen }
}

/// A leaf value of a result row, as the official comparison flattens it.
#[derive(Debug, Clone)]
enum Cell {
    /// A null, or a field the row lacks.
    Null,
    Bool(bool),
    /// Any numeric type, compared within the tolerance.
    Number(f64),
    /// Milliseconds since the epoch.
    Date(i64),
    Text(String),
    /// Anything else, as canonical Extended JSON.
    Other(String),
}

impl Cell {
    fn of(value: &Bson) -> Self {
        match value {
            Bson::Null | Bson::Undefined => Self::Null,
            Bson::Boolean(b) => Self::Bool(*b),
            Bson::Int32(n) => Self::Number(f64::from(*n)),
            Bson::Int64(n) => Self::Number(*n as f64),
            Bson::Double(n) => Self::Number(*n),
            Bson::Decimal128(d) => match d.to_string().parse() {
                Ok(n) => Self::Number(n),
                Err(_) => Self::Other(d.to_string()),
            },
            Bson::DateTime(d) => Self::Date(d.timestamp_millis()),
            Bson::String(s) => Self::Text(s.clone()),
            other => Self::Other(other.clone().into_canonical_extjson().to_string()),
        }
    }

    fn rank(&self) -> u8 {
        match self {
            Self::Null => 0,
            Self::Bool(_) => 1,
            Self::Number(_) => 2,
            Self::Date(_) => 3,
            Self::Text(_) => 4,
            Self::Other(_) => 5,
        }
    }

    /// A total order, so columns and rows sort the same way in both tables.
    fn order(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Bool(a), Self::Bool(b)) => a.cmp(b),
            (Self::Number(a), Self::Number(b)) => a.total_cmp(b),
            (Self::Date(a), Self::Date(b)) => a.cmp(b),
            (Self::Text(a), Self::Text(b)) | (Self::Other(a), Self::Other(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }

    /// Equal, numbers within the tolerance of `expected`.
    fn close_to(&self, expected: &Self) -> bool {
        match (self, expected) {
            (Self::Number(a), Self::Number(b)) => (a - b).abs() <= ATOL + RTOL * b.abs(),
            _ => self.order(expected) == Ordering::Equal,
        }
    }
}

/// A result as columns of leaf values: nested documents and arrays
/// flattened into one column per path, as `compare_fuzzy` does.
#[derive(Debug)]
struct Table {
    rows: usize,
    columns: Vec<Vec<Cell>>,
}

impl Table {
    fn of(rows: &[Document]) -> Self {
        let flat: Vec<Vec<(String, Cell)>> = rows
            .iter()
            .map(|row| {
                let mut leaves = Vec::new();
                for (key, value) in row {
                    flatten(key.clone(), value, &mut leaves);
                }
                leaves
            })
            .collect();
        let mut names: Vec<&str> = Vec::new();
        for (name, _) in flat.iter().flatten() {
            if !names.contains(&name.as_str()) {
                names.push(name);
            }
        }
        let columns = names
            .iter()
            .map(|name| {
                flat.iter()
                    .map(|row| {
                        row.iter()
                            .find(|(n, _)| n == name)
                            .map_or(Cell::Null, |(_, c)| c.clone())
                    })
                    .collect()
            })
            .collect();
        Self {
            rows: rows.len(),
            columns,
        }
    }

    /// The same rows, in any order, with the columns matched by their values
    /// rather than their names.
    fn same_as(&self, other: &Self) -> bool {
        if self.rows != other.rows || self.columns.len() != other.columns.len() {
            return false;
        }
        // Each column of `self` takes the first free column of `other` with
        // the same values, as `compare_fuzzy` matches them.
        let mut taken = vec![false; other.columns.len()];
        let mut mapping = Vec::with_capacity(self.columns.len());
        for column in &self.columns {
            let mine = sorted(column.clone());
            let Some(j) = (0..other.columns.len())
                .find(|&j| !taken[j] && all_close(&sorted(other.columns[j].clone()), &mine))
            else {
                return false;
            };
            taken[j] = true;
            mapping.push(j);
        }
        let mine = self.sorted_rows(&(0..self.columns.len()).collect::<Vec<_>>());
        let theirs = other.sorted_rows(&mapping);
        mine.iter().zip(&theirs).all(|(a, b)| all_close(b, a))
    }

    /// The rows with their cells in the order of `columns`, sorted.
    fn sorted_rows(&self, columns: &[usize]) -> Vec<Vec<Cell>> {
        let mut rows: Vec<Vec<Cell>> = (0..self.rows)
            .map(|i| {
                columns
                    .iter()
                    .map(|&c| self.columns[c][i].clone())
                    .collect()
            })
            .collect();
        rows.sort_by(|a, b| {
            a.iter()
                .zip(b)
                .map(|(x, y)| x.order(y))
                .find(|o| o.is_ne())
                .unwrap_or(Ordering::Equal)
        });
        rows
    }
}

fn flatten(path: String, value: &Bson, leaves: &mut Vec<(String, Cell)>) {
    match value {
        Bson::Document(doc) => {
            for (key, value) in doc {
                flatten(format!("{path}_{key}"), value, leaves);
            }
        }
        Bson::Array(items) => {
            for (i, value) in items.iter().enumerate() {
                flatten(format!("{path}_{i}"), value, leaves);
            }
        }
        leaf => leaves.push((path, Cell::of(leaf))),
    }
}

fn sorted(mut cells: Vec<Cell>) -> Vec<Cell> {
    cells.sort_by(Cell::order);
    cells
}

fn all_close(cells: &[Cell], expected: &[Cell]) -> bool {
    cells.len() == expected.len() && cells.iter().zip(expected).all(|(a, b)| a.close_to(b))
}
