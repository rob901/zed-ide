use std::{ops::Range, rc::Rc};

/// Checking happens synchronously on the main thread, so very large prompts
/// (usually pasted logs or files) are skipped to keep typing responsive.
const MAX_CHECKED_TEXT_LEN: usize = 20_000;

pub trait SpellChecker {
    /// Returns the byte ranges of misspelled words, in ascending order.
    fn check(&self, text: &str) -> Vec<Range<usize>>;
    fn suggestions(&self, word: &str) -> Vec<String>;
    /// Adds the word to the user's dictionary.
    fn learn_word(&self, word: &str);
}

/// Returns the operating system's spell checker, if it has one we support.
pub fn system_spell_checker() -> Option<Rc<dyn SpellChecker>> {
    #[cfg(target_os = "macos")]
    {
        macos::MacSpellChecker::new().map(|checker| Rc::new(checker) as Rc<dyn SpellChecker>)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Returns the misspelled words in a prompt, leaving out anything that looks like
/// code, a path, a command, or an identifier rather than prose.
pub fn misspelled_ranges(text: &str, checker: &dyn SpellChecker) -> Vec<Range<usize>> {
    if text.len() > MAX_CHECKED_TEXT_LEN {
        return Vec::new();
    }
    let code_ranges = code_ranges(text);
    checker
        .check(text)
        .into_iter()
        .filter(|range| {
            !code_ranges
                .iter()
                .any(|code| code.start < range.end && range.start < code.end)
                && !is_code_like(
                    text.get(surrounding_token_range(text, range))
                        .unwrap_or_default(),
                )
        })
        .collect()
}

fn code_ranges(text: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut in_fence = false;
    let mut line_start = 0;
    for line in text.split_inclusive('\n') {
        let line_end = line_start + line.len();
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            ranges.push(line_start..line_end);
        } else if in_fence {
            ranges.push(line_start..line_end);
        } else {
            let mut span_start = None;
            for (index, _) in line.match_indices('`') {
                match span_start.take() {
                    Some(start) => ranges.push(start..line_start + index + 1),
                    None => span_start = Some(line_start + index),
                }
            }
            // An unclosed span is most likely still being typed.
            if let Some(start) = span_start {
                ranges.push(start..line_end);
            }
        }
        line_start = line_end;
    }
    ranges
}

/// Returns the whitespace-delimited token that contains the given range.
pub fn surrounding_token_range(text: &str, range: &Range<usize>) -> Range<usize> {
    let before = text.get(..range.start).unwrap_or_default();
    let after = text.get(range.end..).unwrap_or_default();
    let start = before
        .char_indices()
        .rev()
        .find(|(_, character)| character.is_whitespace())
        .map_or(0, |(index, character)| index + character.len_utf8());
    let end = after
        .find(char::is_whitespace)
        .map_or(text.len(), |index| range.end + index);
    start..end
}

/// Finds a word in part of the text, ignoring matches inside longer words.
pub fn find_whole_word(text: &str, search_range: Range<usize>, word: &str) -> Option<Range<usize>> {
    let search_start = search_range.start;
    text.get(search_range)?
        .match_indices(word)
        .map(|(index, word)| search_start + index..search_start + index + word.len())
        .find(|range| {
            let before = text.get(..range.start).unwrap_or_default();
            let after = text.get(range.end..).unwrap_or_default();
            !before
                .chars()
                .next_back()
                .is_some_and(char::is_alphanumeric)
                && !after.chars().next().is_some_and(char::is_alphanumeric)
        })
}

fn is_code_like(token: &str) -> bool {
    const QUOTES_AND_BRACKETS: &[char] = &[
        '(', ')', '[', ']', '{', '}', '"', '\'', '“', '”', '‘', '’', '*',
    ];
    // Leading dots are kept so that names like `.gitignore` still count as code.
    let token = token
        .trim_start_matches(QUOTES_AND_BRACKETS)
        .trim_end_matches(|character: char| {
            QUOTES_AND_BRACKETS.contains(&character)
                || matches!(character, '.' | ',' | ';' | ':' | '!' | '?' | '…')
        });

    token.starts_with('-')
        || token
            .chars()
            .any(|character| character.is_numeric() || "/\\_@#=<>$~|&+:.".contains(character))
        || token
            .chars()
            .zip(token.chars().skip(1))
            .any(|(current, next)| current.is_lowercase() && next.is_uppercase())
        || !token.chars().any(char::is_lowercase) && token.chars().any(char::is_uppercase)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::SpellChecker;
    use objc2::{MainThreadMarker, rc::Retained};
    use objc2_app_kit::NSSpellChecker;
    use objc2_foundation::{NSRange, NSString, NSTextCheckingType};
    use std::{ops::Range, ptr};

    pub struct MacSpellChecker(Retained<NSSpellChecker>);

    impl MacSpellChecker {
        /// `NSSpellChecker` isn't documented as thread-safe, so it's only available
        /// on the main thread. This also keeps it out of tests, whose results would
        /// otherwise depend on the machine's language and dictionary.
        pub fn new() -> Option<Self> {
            MainThreadMarker::new()?;
            Some(Self(NSSpellChecker::sharedSpellChecker()))
        }
    }

    impl SpellChecker for MacSpellChecker {
        fn check(&self, text: &str) -> Vec<Range<usize>> {
            let string = NSString::from_str(text);
            // SAFETY: The range covers exactly the string, there are no options whose
            // value types could be wrong, and the word count may be null.
            let results = unsafe {
                self.0
                    .checkString_range_types_options_inSpellDocumentWithTag_orthography_wordCount(
                        &string,
                        NSRange::new(0, string.length()),
                        NSTextCheckingType::Spelling.0,
                        None,
                        0,
                        None,
                        ptr::null_mut(),
                    )
            };

            let mut byte_offsets = Vec::with_capacity(string.length() + 1);
            for (index, character) in text.char_indices() {
                byte_offsets.extend(std::iter::repeat_n(index, character.len_utf16()));
            }
            byte_offsets.push(text.len());

            results
                .iter()
                .filter_map(|result| {
                    let range = result.range();
                    let start = *byte_offsets.get(range.location)?;
                    let end = *byte_offsets.get(range.location.checked_add(range.length)?)?;
                    Some(start..end)
                })
                .collect()
        }

        fn suggestions(&self, word: &str) -> Vec<String> {
            let word = NSString::from_str(word);
            self.0
                .guessesForWordRange_inString_language_inSpellDocumentWithTag(
                    NSRange::new(0, word.length()),
                    &word,
                    None,
                    0,
                )
                .map(|guesses| guesses.iter().map(|guess| guess.to_string()).collect())
                .unwrap_or_default()
        }

        fn learn_word(&self, word: &str) {
            self.0.learnWord(&NSString::from_str(word));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FlagEverything;

    impl SpellChecker for FlagEverything {
        fn check(&self, text: &str) -> Vec<Range<usize>> {
            let mut ranges = Vec::new();
            let mut start = None;
            for (index, character) in text.char_indices() {
                if character.is_alphabetic() {
                    start.get_or_insert(index);
                } else if let Some(start) = start.take() {
                    ranges.push(start..index);
                }
            }
            if let Some(start) = start {
                ranges.push(start..text.len());
            }
            ranges
        }

        fn suggestions(&self, _word: &str) -> Vec<String> {
            Vec::new()
        }

        fn learn_word(&self, _word: &str) {}
    }

    #[track_caller]
    fn assert_checked_words(text: &str, expected: &[&str]) {
        let words = misspelled_ranges(text, &FlagEverything)
            .into_iter()
            .map(|range| &text[range])
            .collect::<Vec<_>>();
        assert_eq!(words, expected);
    }

    #[test]
    fn test_prose_is_checked() {
        assert_checked_words(
            "(teh) \"wrld\", **bold** café. Héllo!",
            &["teh", "wrld", "bold", "café", "Héllo"],
        );
    }

    #[test]
    fn test_code_is_not_checked() {
        assert_checked_words("run `carg tset` now", &["run", "now"]);
        assert_checked_words("run `carg tset", &["run"]);
        assert_checked_words("before\n```rs\nfn mian\n```\nafter", &["before", "after"]);
        assert_checked_words(
            "see src/mian.rs mian.rs .gitignore my_var myVar HTTP --forse @fiel /comand x86 end",
            &["see", "end"],
        );
        assert_checked_words("https://exmple.com/a?b=c", &[]);
    }

    #[test]
    fn test_find_whole_word() {
        assert_eq!(find_whole_word("then the end", 0..12, "the"), Some(5..8));
        assert_eq!(find_whole_word("then", 0..3, "the"), None);
        assert_eq!(find_whole_word("the end", 4..7, "the"), None);
    }

    #[test]
    fn test_very_long_text_is_not_checked() {
        assert_checked_words(&"word ".repeat(MAX_CHECKED_TEXT_LEN), &[]);
    }
}
