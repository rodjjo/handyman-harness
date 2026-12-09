//! The query-string dialect every resource parses (`one_or_many`, `truthy`, `flag`).
//!
//! Part of the Docker API subset; the router and the shared state live in the parent module.

use super::*;

/// A query parameter the client may send once or repeatedly (`t=a` or `t=a&t=b`).
pub(crate) fn one_or_many<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(one)) => vec![one],
        Some(OneOrMany::Many(many)) => many,
    })
}

/// The strings the Docker client uses for a boolean query (`1`, `true`, `True`).
pub(crate) fn truthy(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

/// A query flag the Docker client writes as `1`, `0`, `true`, `false` or a bare presence.
pub(crate) fn flag(value: Option<&String>) -> bool {
    match value.map(String::as_str) {
        None | Some("0") | Some("false") => false,
        Some(_) => true,
    }
}
