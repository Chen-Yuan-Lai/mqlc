//! Value grounding: the index of a database's string values that `mqlc
//! profile` writes, and the values in it that match a question's words
//! (ADR 0021).

use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::mdl::{MdlError, read_json, write_json};

const VALUES_FILE: &str = "values.json";
/// Words of the question looked up together, at most.
const MAX_WORDS: usize = 4;
/// The least Jaro-Winkler similarity of a value to the words it matches.
const MIN_SIMILARITY: f64 = 0.9;
/// Values put in the prompt, at most.
const MAX_MATCHES: usize = 10;
/// Words that say nothing about a value by themselves.
const STOP_WORDS: &str = "a about above after all also am among an and any are as at be been \
    before being below between both but by can could did do does doing during each either for from \
    further had has have having he her here hers him his how i if in into is it its itself me more \
    most my no nor not of off on once only or other our out over own please same she should so \
    some such than that the their them then there these they this those through to too under until \
    up very was we were what when where whether which while who whom whose why will with would you \
    your";

/// The string values of a database's fields with too many distinct values
/// to be listed in the MDL (`profile::ENUM_LIMIT`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ValueIndex {
    pub fields: Vec<FieldValues>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FieldValues {
    pub collection: String,
    /// The field's dot-notation path.
    pub field: String,
    /// In order, each once.
    pub values: Vec<String>,
}

impl ValueIndex {
    /// Writes `values.json` into `dir`, which must exist.
    pub(crate) fn save(&self, dir: &Path) -> Result<(), MdlError> {
        write_json(&dir.join(VALUES_FILE), self)
    }

    pub fn load(dir: &Path) -> Result<Self, MdlError> {
        read_json(&dir.join(VALUES_FILE))
    }
}

/// A value of the database that matches words of a question.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Match<'a> {
    pub collection: &'a str,
    pub field: &'a str,
    pub value: &'a str,
}

/// One value of the index.
struct Entry {
    text: Text,
    /// The place of its field in the index, and its own in the field.
    field: usize,
    value: usize,
}

/// A `ValueIndex` ready to be searched. A question has some 60 phrases and a
/// database up to a million values, too many pairs to compare
/// each in full: values are kept by length, those of a length no similar text
/// can have are passed over, and the rest compared only when they have enough
/// characters in common.
pub(crate) struct Lookup {
    index: ValueIndex,
    /// Shortest first.
    values: Vec<Entry>,
    /// The `letters` of each of `values`, side by side to be scanned fast.
    letters: Vec<Letters>,
}

impl Lookup {
    pub fn new(index: ValueIndex) -> Self {
        let mut values: Vec<Entry> = Vec::new();
        for (field, of) in index.fields.iter().enumerate() {
            let texts = of.values.iter().map(|v| Text::of(v));
            values.extend(
                texts
                    .enumerate()
                    .map(|(value, text)| Entry { text, field, value }),
            );
        }
        values.sort_by_key(|e| e.text.chars);
        let letters = values.iter().map(|e| letters(&e.text.text)).collect();
        Self {
            index,
            values,
            letters,
        }
    }

    pub fn index(&self) -> &ValueIndex {
        &self.index
    }

    /// The values most like words of `question`, best first: those equal to
    /// them but for case lead. Of equals, the longer value, then the index's
    /// order.
    pub fn matches(&self, question: &str) -> Vec<Match<'_>> {
        // The best similarity of each value found, by its place in `values`.
        let mut best: HashMap<usize, f64> = HashMap::new();
        for phrase in phrases(question) {
            self.similar(&Text::of(phrase), |i, similarity| {
                let best = best.entry(i).or_default();
                *best = best.max(similarity);
            });
        }
        let mut found: Vec<(f64, &Entry)> = best
            .into_iter()
            .map(|(i, similarity)| (similarity, &self.values[i]))
            .collect();
        found.sort_by(|(s, a), (t, b)| {
            t.total_cmp(s)
                .then(b.text.chars.cmp(&a.text.chars))
                .then((a.field, a.value).cmp(&(b.field, b.value)))
        });
        found
            .into_iter()
            .take(MAX_MATCHES)
            .map(|(_, entry)| {
                let field = &self.index.fields[entry.field];
                Match {
                    collection: &field.collection,
                    field: &field.field,
                    value: &field.values[entry.value],
                }
            })
            .collect()
    }

    /// Calls `found` with the place and similarity of each value whose
    /// similarity to `phrase` is `MIN_SIMILARITY` or more.
    fn similar(&self, phrase: &Text, mut found: impl FnMut(usize, f64)) {
        let phrase_letters = letters(&phrase.text);
        let mut start = 0;
        for of_length in self.values.chunk_by(|a, b| a.text.chars == b.text.chars) {
            let range = start..start + of_length.len();
            start = range.end;
            let length = of_length[0].text.chars;
            let needed = common_needed(phrase.chars, length, MAX_PREFIX);
            if needed > phrase.chars.min(length) {
                continue;
            }
            for i in range {
                let common = common(&phrase_letters, &self.letters[i]);
                if common < needed {
                    continue;
                }
                let value = &self.values[i].text.text;
                let prefix = shared_prefix(&phrase.text, value);
                if common >= common_needed(phrase.chars, length, prefix) {
                    let similarity = strsim::jaro_winkler(&phrase.text, value);
                    if similarity >= MIN_SIMILARITY {
                        found(i, similarity);
                    }
                }
            }
        }
    }
}

/// The first characters whose agreement Winkler rewards, a tenth of what
/// Jaro lacks for each.
const MAX_PREFIX: usize = 4;

fn shared_prefix(a: &str, b: &str) -> usize {
    let same = a.chars().zip(b.chars()).take(MAX_PREFIX);
    same.take_while(|(a, b)| a == b).count()
}

/// The characters texts of `a` and `b` characters that share their first
/// `prefix` must have in common to be `MIN_SIMILARITY` alike; more than
/// either has when they cannot be. With m of them matched, Jaro is at most
/// (m/a + m/b + 1) / 3.
fn common_needed(a: usize, b: usize, prefix: usize) -> usize {
    if a == 0 || b == 0 {
        return usize::MAX;
    }
    let bonus = 0.1 * prefix as f64;
    let jaro = (MIN_SIMILARITY - bonus) / (1.0 - bonus);
    let (a, b) = (a as f64, b as f64);
    // The last term is for rounding.
    ((3.0 * jaro - 1.0) * a * b / (a + b) - 1e-6).ceil() as usize
}

/// Every one to `MAX_WORDS` successive words of `question`, as written there
/// less punctuation at either end, except stop words and numbers alone.
fn phrases(question: &str) -> BTreeSet<&str> {
    let words: Vec<&str> = question
        .split_whitespace()
        .map(|w| w.trim_matches(|c: char| !c.is_alphanumeric()))
        .filter(|w| !w.is_empty())
        .collect();
    // Each word is a slice of `question`, so a phrase is the slice between
    // its first word's start and its last one's end.
    let start = |w: &str| w.as_ptr() as usize - question.as_ptr() as usize;
    let mut phrases = BTreeSet::new();
    for first in 0..words.len() {
        for phrase in (1..=MAX_WORDS).filter_map(|n| words.get(first..first + n)) {
            if phrase.iter().any(|w| says_something(w)) {
                let last = phrase[phrase.len() - 1];
                phrases.insert(&question[start(phrase[0])..start(last) + last.len()]);
            }
        }
    }
    phrases
}

/// Whether `word` is neither a stop word nor a number.
fn says_something(word: &str) -> bool {
    let word = word.to_lowercase();
    word.contains(char::is_alphabetic) && !STOP_WORDS.split_whitespace().any(|s| s == word)
}

/// A text as compared: without surrounding whitespace, in lower case.
struct Text {
    text: String,
    chars: usize,
}

impl Text {
    fn of(text: &str) -> Self {
        let text = text.trim().to_lowercase();
        Self {
            chars: text.chars().count(),
            text,
        }
    }
}

/// How many characters of a text fall in each bucket, by code modulo 32. A
/// count stops at 255, more than a phrase has.
type Letters = [u8; 32];

fn letters(text: &str) -> Letters {
    let mut letters = Letters::default();
    for c in text.chars() {
        let count = &mut letters[c as usize % 32];
        *count = count.saturating_add(1);
    }
    letters
}

/// The most characters two texts can have in common. Written for the
/// compiler to vectorize: it runs for most pairs of phrase and value.
fn common(a: &Letters, b: &Letters) -> usize {
    let least: Letters = std::array::from_fn(|i| a[i].min(b[i]));
    usize::from(least.iter().map(|n| u16::from(*n)).sum::<u16>())
}
