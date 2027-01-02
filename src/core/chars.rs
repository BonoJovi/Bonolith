//! Character-class predicates for Japanese text, shared by the dictionary,
//! the engine and the LLM scorer so every module agrees on what counts as
//! kanji, katakana or hiragana. `src/bin/generate_dict.rs` uses them too.

/// CJK Unified Ideographs and Extension A.
pub fn is_kanji(c: char) -> bool {
    ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c)
}

/// Full-width katakana ァ–ヶ. The prolonged sound mark ー is not included.
pub fn is_katakana(c: char) -> bool {
    ('\u{30A1}'..='\u{30F6}').contains(&c)
}

/// The whole Hiragana block (U+3040–U+309F), including ゛゜ゝゞゟ.
pub fn is_hiragana(c: char) -> bool {
    ('\u{3040}'..='\u{309F}').contains(&c)
}

/// True if `s` has at least one kanji.
pub fn contains_kanji(s: &str) -> bool {
    s.chars().any(is_kanji)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_each_script() {
        assert!(is_kanji('漢') && is_kanji('㐀'));
        assert!(!is_kanji('か') && !is_kanji('カ'));
        assert!(is_katakana('ァ') && is_katakana('ヶ'));
        assert!(!is_katakana('ー') && !is_katakana('か'));
        assert!(is_hiragana('ぁ') && is_hiragana('ゞ'));
        assert!(!is_hiragana('カ'));
        assert!(contains_kanji("食べる") && !contains_kanji("たべる"));
    }
}
