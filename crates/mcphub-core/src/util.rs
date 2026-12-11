//! Petits utilitaires partagés.

/// Count compact JSON without allocating a second encoded payload. Cache
/// admission and client usage must agree on escaping and multibyte text.
pub fn json_size(value: &impl serde::Serialize) -> serde_json::Result<usize> {
    struct ByteCount(usize);

    impl std::io::Write for ByteCount {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut count = ByteCount(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// Garde les `max` premiers caractères (pas octets : jamais de coupe au milieu d'un caractère
/// multi-octet) et ajoute `suffix` seulement si le texte a été coupé.
pub fn truncate_chars(text: &str, max: usize, suffix: &str) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}{}", &text[..cut], suffix),
        None => text.to_string(),
    }
}

/// Compact JSON with every object's keys sorted lexicographically, recursively.
/// Independent of `serde_json`'s `preserve_order` feature, so hashes and cache keys stay stable
/// even when a dependency enables `preserve_order`.
pub fn canonical_json(value: &serde_json::Value) -> String {
    fn write_canonical(value: &serde_json::Value, out: &mut String) {
        match value {
            serde_json::Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write_canonical(item, out);
                }
                out.push(']');
            }
            serde_json::Value::Object(map) => {
                let mut entries: Vec<(&str, &serde_json::Value)> =
                    map.iter().map(|(key, val)| (key.as_str(), val)).collect();
                entries.sort_unstable_by_key(|(key, _)| *key);
                out.push('{');
                for (index, (key, val)) in entries.into_iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    if let Ok(encoded_key) = serde_json::to_string(key) {
                        out.push_str(&encoded_key);
                    }
                    out.push(':');
                    write_canonical(val, out);
                }
                out.push('}');
            }
            scalar => {
                if let Ok(encoded) = serde_json::to_string(scalar) {
                    out.push_str(&encoded);
                }
            }
        }
    }
    let mut out = String::new();
    write_canonical(value, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::{canonical_json, truncate_chars};
    use serde_json::json;

    #[test]
    fn canonical_json_sorts_nested_keys_regardless_of_insertion_order() {
        let first = json!({
            "z": 1,
            "a": { "d": true, "b": [ { "y": 2, "x": 1 }, "ok" ] }
        });
        let second = json!({
            "a": { "b": [ { "x": 1, "y": 2 }, "ok" ], "d": true },
            "z": 1
        });
        let expected = r#"{"a":{"b":[{"x":1,"y":2},"ok"],"d":true},"z":1}"#;
        assert_eq!(canonical_json(&first), expected);
        assert_eq!(canonical_json(&second), expected);
    }

    #[test]
    fn coupe_en_caracteres_avec_suffixe_si_coupe() {
        assert_eq!(truncate_chars("court", 5, "…"), "court");
        assert_eq!(truncate_chars("courte", 5, "…"), "court…");
        assert_eq!(truncate_chars("éèàùç€", 3, " [...]"), "éèà [...]");
        assert_eq!(truncate_chars("搜索工具", 2, ""), "搜索");
        assert_eq!(truncate_chars("", 0, " [tronque]"), "");
        assert_eq!(truncate_chars("a", 0, " [tronque]"), " [tronque]");
    }
}
