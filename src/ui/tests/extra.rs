use super::*;

#[test]
fn warnings_and_search_query_are_sanitized_without_debug_quotes() {
    let warning = popup_warning(&["scancel failed\nline two\x1b[31m".into()], true);
    assert_eq!(warning, " | scancel failed\\nline two\\x1b[31m");

    let footer = footer_text(3, 0, "train\nrun", &warning, "");
    assert!(footer.contains("search=train\\nrun"));
    assert!(!footer.contains("search=\""));
}

#[test]
fn help_frame_and_search_prompt_truncate_to_terminal_width() {
    let frame = help_frame(0, 20, 5);
    assert_eq!(frame.len(), 5);
    for line in &frame {
        assert!(UnicodeWidthStr::width(line.as_str()) <= 19);
    }
    assert!(help_frame(0, 20, 0).is_empty());

    let prompt = search_prompt_line("abc\x1b[2Jdefghijklmnop", 20);
    assert!(!prompt.contains("\x1b[2J"));
    assert!(UnicodeWidthStr::width(prompt.as_str()) <= 19);
}

#[test]
fn record_refresh_error_sanitizes_and_deduplicates_consecutive_failures() {
    let mut warnings = Vec::new();
    assert!(record_refresh_error(&mut warnings, "boom\nline2"));
    assert_eq!(warnings, vec!["refresh: boom\\nline2"]);
    assert!(!record_refresh_error(&mut warnings, "boom\nline2"));
    assert_eq!(warnings.len(), 1);
    assert!(record_refresh_error(&mut warnings, "other error"));
    assert_eq!(warnings.len(), 2);
}
