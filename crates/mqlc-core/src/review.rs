//! Result review's feedback: a candidate's own result, as the model is shown
//! it (ADR 0022).

use mongodb::bson::{Bson, Document};

const MAX_ROWS: usize = 5;
const MAX_CHARS: usize = 100;
const MAX_ELEMENTS: usize = 3;

/// The user turn that shows the model what its pipeline returned.
pub(crate) fn feedback(rows: &[Document]) -> String {
    let result = if rows.is_empty() {
        "The pipeline returned no documents.".to_string()
    } else {
        let mut fields: Vec<&str> = Vec::new();
        for field in rows.iter().flat_map(Document::keys) {
            if !fields.contains(&field.as_str()) {
                fields.push(field);
            }
        }
        let first: Vec<String> = rows
            .iter()
            .take(MAX_ROWS)
            .map(|row| {
                shortened(Bson::Document(row.clone()))
                    .into_relaxed_extjson()
                    .to_string()
            })
            .collect();
        format!(
            "Output fields: {}\nNumber of documents: {}\nFirst documents (at most {MAX_ROWS}; \
             strings cut to {MAX_CHARS} characters, arrays to {MAX_ELEMENTS} elements):\n{}",
            fields.join(", "),
            rows.len(),
            first.join("\n")
        )
    };
    format!(
        "The pipeline in your reply ran. Check whether its result answers the request.\n\n\
         {result}\n\n\
         If the result answers the request, reply with the same answer again. If it does not, \
         correct the pipeline and reply with the whole answer again, in the same format."
    )
}

/// `value` with its strings and arrays cut, at any depth.
fn shortened(value: Bson) -> Bson {
    match value {
        Bson::String(s) => Bson::String(s.chars().take(MAX_CHARS).collect()),
        Bson::Array(items) => Bson::Array(
            items
                .into_iter()
                .take(MAX_ELEMENTS)
                .map(shortened)
                .collect(),
        ),
        Bson::Document(doc) => {
            Bson::Document(doc.into_iter().map(|(k, v)| (k, shortened(v))).collect())
        }
        other => other,
    }
}
