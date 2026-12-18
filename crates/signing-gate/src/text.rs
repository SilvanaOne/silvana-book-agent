//! The one rule for the characters kept out of log text.

/// Whether `c` is unsafe in a log line: a control character, a line separator or a bidi mark.
pub fn is_log_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{200E}' | '\u{200F}')
        || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}
