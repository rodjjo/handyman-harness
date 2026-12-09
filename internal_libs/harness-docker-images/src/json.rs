//! One fact about **Docker's JSON dialect**, kept in one place: a field it has nothing to say about is
//! written as **`null`**, not left out.
//!
//! `#[serde(default)]` covers a field that is *missing*; an explicit `null` for a `Vec` or a map is a
//! type error, and that error is invisible until a real image or a real client arrives. Both halves of
//! this feature have now been bitten by it, which is why the helper lives here rather than in each crate:
//!
//! * a **create request** from the `docker` CLI carries `"Env":null`, `"Labels":null`,
//!   `"HostConfig":{"Binds":null,…}` — every create failed with *"the create request is not valid JSON:
//!   invalid type: null, expected a sequence"* until `harness-docker-admin` read them this way;
//! * an **image configuration** from a real registry does the same. `ubuntu:22.04`, pulled from Docker
//!   Hub by an agent's `image_pull`, carries `"Entrypoint": null` — Ubuntu's images have no entrypoint —
//!   and the pull was refused with the same sentence (measured, from the operator's report:
//!   *"can our harness pull ubuntu 22.04 … without having an error"*). `debian`, `alpine` and the rest
//!   happen not to send a null entrypoint, which is exactly why a fixture-built test never saw it.

/// **Which fields**: the ones a client or an image says nothing about — optional metadata. A field the
/// format *requires* (a manifest's `layers`, a descriptor's `digest` and `size`) is deliberately left
/// strict: a `null` there is a malformed document, and reading it as "nothing" would turn a broken
/// manifest into an image with no layers instead of the refusal it deserves.
///
/// Read a field that may be `null` as its default.
///
/// Use with `#[serde(default, deserialize_with = "null_default")]`: `default` covers the missing case and
/// this covers the explicit `null`, and both mean the same thing to the caller — nothing was said, so the
/// field keeps its default (an empty list, an empty map, an empty string).
pub fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    // `Deserialize` is the trait that gives `Option::<T>::deserialize`, and it is not in scope by name in
    // this module otherwise: `serde::Deserialize` is used only through the where-clause.
    use serde::Deserialize as _;
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;

    #[derive(Debug, Default, Deserialize)]
    #[serde(default)]
    struct Fields {
        #[serde(deserialize_with = "null_default")]
        list: Vec<String>,
        #[serde(deserialize_with = "null_default")]
        map: std::collections::BTreeMap<String, String>,
        #[serde(deserialize_with = "null_default")]
        text: String,
    }

    #[test]
    fn a_null_field_reads_as_its_default_and_so_does_a_missing_one() {
        // The three spellings a Docker document may use for "nothing here", all meaning the same thing.
        for body in [
            r#"{"list":null,"map":null,"text":null}"#,
            r#"{}"#,
            r#"{"list":[],"map":{},"text":""}"#,
        ] {
            let fields: Fields = serde_json::from_str(body).expect(body);
            assert!(fields.list.is_empty(), "{body}");
            assert!(fields.map.is_empty(), "{body}");
            assert_eq!(fields.text, "", "{body}");
        }
        // A field that *is* there still reads.
        let fields: Fields = serde_json::from_str(r#"{"list":["a"],"map":{"k":"v"},"text":"t"}"#).expect("a document");
        assert_eq!(fields.list, vec!["a"]);
        assert_eq!(fields.map.get("k").map(String::as_str), Some("v"));
        assert_eq!(fields.text, "t");
    }
}
