//! Unicode normalization and LIKE escaping shared by asset catalog reads and writes.

use icu_normalizer::ComposingNormalizerBorrowed;

/// Escape character used by every asset-search `LIKE ... ESCAPE '!'` clause.
pub(crate) const LIKE_ESCAPE: char = '!';

/// Canonical form used both when indexing a display name and when matching a query term.
///
/// NFKC folds compatibility characters (full-width Latin and digits, ideographic space and
/// CJK compatibility ideographs); Unicode lowercase then folds letter case. The stored
/// display name is never rewritten: only the derived `name_search` column uses this form.
pub(crate) fn normalize_search_text(value: &str) -> String {
    const NFKC: ComposingNormalizerBorrowed<'static> = ComposingNormalizerBorrowed::new_nfkc();
    NFKC.normalize(value).to_lowercase()
}

/// Whitespace-delimited, normalized, de-duplicated search terms.
///
/// Empty input (or whitespace only) yields no terms, which keeps the existing unfiltered
/// directory behaviour for scopes that do not require a query. Each remaining term is a
/// literal substring match; there is no tokenizer and no minimum character count.
pub(crate) fn search_terms(query: &str) -> Vec<String> {
    let normalized = normalize_search_text(query);
    let mut terms: Vec<String> = Vec::new();
    for term in normalized.split_whitespace() {
        if !terms.iter().any(|seen| seen.as_str() == term) {
            terms.push(term.to_owned());
        }
    }
    terms
}

/// Escape `LIKE` wildcards and the escape character so a user term matches literally.
pub(crate) fn escape_like(term: &str) -> String {
    let mut escaped = String::with_capacity(term.len());
    for ch in term.chars() {
        if ch == LIKE_ESCAPE || ch == '%' || ch == '_' {
            escaped.push(LIKE_ESCAPE);
        }
        escaped.push(ch);
    }
    escaped
}

/// `%<escaped term>%` pattern for containment matching with [`LIKE_ESCAPE`].
pub(crate) fn contains_pattern(term: &str) -> String {
    format!("%{}%", escape_like(term))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_folds_width_case_and_composition_but_keeps_chinese() {
        assert_eq!(normalize_search_text("ＡＢＣ"), "abc");
        assert_eq!(normalize_search_text("ａｂｃ"), "abc");
        assert_eq!(normalize_search_text("Étoile"), "étoile");
        assert_eq!(normalize_search_text("E\u{0301}toile"), "étoile");
        assert_eq!(normalize_search_text("ＡＢＣ　女仆"), "abc 女仆");
        assert_eq!(normalize_search_text("枫璃女仆"), "枫璃女仆");
        assert_eq!(normalize_search_text("100%_!\\"), "100%_!\\");
    }

    #[test]
    fn search_terms_split_unicode_whitespace_after_normalization_and_deduplicate() {
        assert_eq!(
            search_terms(" 枫璃　女仆\t和服 "),
            vec!["枫璃".to_owned(), "女仆".to_owned(), "和服".to_owned()]
        );
        assert_eq!(
            search_terms("ＡＢＣ　ａｂｃ"),
            vec!["abc".to_owned()],
            "duplicates are removed after NFKC and lowercase folding"
        );
        assert_eq!(
            search_terms("和服 女仆 和服"),
            vec!["和服".to_owned(), "女仆".to_owned()]
        );
        assert!(search_terms(" \u{3000}\t\n").is_empty());
    }

    #[test]
    fn like_patterns_escape_percent_underscore_and_escape_char_but_not_backslash() {
        assert_eq!(escape_like("100%_!\\"), "100!%!_!!\\");
        assert_eq!(contains_pattern("100%_!\\"), "%100!%!_!!\\%");
        assert_eq!(escape_like("\\女仆"), "\\女仆");
        assert_eq!(contains_pattern("枫璃"), "%枫璃%");
    }
}
