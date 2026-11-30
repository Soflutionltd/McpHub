//! Petits utilitaires partagés.

/// Garde les `max` premiers caractères (pas octets : jamais de coupe au milieu d'un caractère
/// multi-octet) et ajoute `suffix` seulement si le texte a été coupé.
pub fn truncate_chars(text: &str, max: usize, suffix: &str) -> String {
    match text.char_indices().nth(max) {
        Some((cut, _)) => format!("{}{}", &text[..cut], suffix),
        None => text.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_chars;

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
