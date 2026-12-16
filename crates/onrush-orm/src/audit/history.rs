//! Trusted, opt-in history. A snapshot can contain private fields, so it has no Debug impl.
use super::{BTreeSet, Error, Json, Result};

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    pub version: Option<i64>,
    pub document: Json,
}
#[doc(hidden)]
pub fn snapshot(value: &impl crate::json_column::Wire, version: Option<i64>) -> Result<Snapshot> {
    let invalid = || Error::internal("Cannot save document history.");
    let document = match value.encoded().map_err(|_| invalid())? {
        Some(text) => serde_json::from_str(&text).map_err(|_| invalid())?,
        None => Json::Null,
    };
    Ok(Snapshot { document, version })
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Revision {
    pub before: Option<Snapshot>,
    pub after: Snapshot,
}
pub struct RevisionPage {
    pub entries: Vec<Revision>,
    pub next: Option<i64>,
}

/// One event and the private revision saved by that same write.
/// Deliberately has no Debug or Serialize implementation.
pub struct HistoryEntry {
    /// The event with the viewer's field visibility rules applied.
    pub event: super::AuditEntry,
    /// Full documents, absent for older events and lifecycle operations.
    pub revision: Option<Revision>,
}

/// Newest first. Only pass explicitly selected fields to a template.
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    /// Exclusive event cursor, including events without documents.
    pub next: Option<i64>,
}

/// Distinguish array positions from keys like employee id "0".
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PathPart {
    Key(String),
    Index(usize),
}
pub struct DocumentChange<'a> {
    pub path: Vec<PathPart>,
    pub before: Option<&'a Json>,
    pub after: Option<&'a Json>,
}
/// Compare fields in key order and arrays in numeric order. A missing value differs from null.
pub fn document_diff<'a>(before: &'a Json, after: &'a Json) -> Vec<DocumentChange<'a>> {
    fn walk<'a>(
        a: Option<&'a Json>,
        b: Option<&'a Json>,
        path: &mut Vec<PathPart>,
        out: &mut Vec<DocumentChange<'a>>,
    ) {
        if a == b {
            return;
        }
        match (a, b) {
            (Some(Json::Object(x)), Some(Json::Object(y))) => {
                for key in x.keys().chain(y.keys()).collect::<BTreeSet<_>>() {
                    path.push(PathPart::Key(key.clone()));
                    walk(x.get(key), y.get(key), path, out);
                    path.pop();
                }
            }
            (Some(Json::Array(x)), Some(Json::Array(y))) => {
                for i in 0..x.len().max(y.len()) {
                    path.push(PathPart::Index(i));
                    walk(x.get(i), y.get(i), path, out);
                    path.pop();
                }
            }
            _ => out.push(DocumentChange {
                path: path.clone(),
                before: a,
                after: b,
            }),
        }
    }
    let mut out = vec![];
    walk(Some(before), Some(after), &mut vec![], &mut out);
    out
}
