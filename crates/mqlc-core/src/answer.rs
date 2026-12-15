//! Answer fields: the output fields the model says answer the question. The
//! query handed to the user returns only those; the others are incidental
//! (experiment F4, ADR 0016).

use mongodb::bson::{Document, doc};

use crate::engine::Query;

/// Appended to the system prompt, after a blank line (and after the rules,
/// if any), when answer fields are on.
pub const PROMPT: &str = "\
# ANSWER FIELDS

After AGGREGATION_PIPELINE, add one more constant to the code:

```python
ANSWER_FIELDS = [\"<field_1>\", \"<field_2>\"]
```

ANSWER_FIELDS lists the fields of the pipeline's output documents that answer the request. Leave out every other output field, such as ids or values the pipeline only uses to filter, sort or join, unless the request asks for them. The pipeline may keep those fields when it needs them: only the fields in ANSWER_FIELDS are returned to the user.";

/// `query` with a last `$project` that keeps only `fields`. A field under
/// another listed field is left to it (MongoDB refuses both), and `_id` is
/// dropped unless a field is `_id` or under it.
pub fn deliver(query: &Query, fields: &[String]) -> Query {
    let under_another = |f: &str| {
        fields
            .iter()
            .any(|other| f.starts_with(&format!("{other}.")))
    };
    let keeps_id = fields.iter().any(|f| f == "_id" || f.starts_with("_id."));
    let mut project = Document::new();
    if !keeps_id {
        project.insert("_id", 0);
    }
    for field in fields.iter().filter(|f| !under_another(f)) {
        project.insert(field.clone(), 1);
    }
    let mut pipeline = query.pipeline.clone();
    pipeline.push(doc! { "$project": project });
    Query {
        collection: query.collection.clone(),
        pipeline,
    }
}
