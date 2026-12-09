//! Deterministic, word-boundary-aware dictionary post-processing shared by all
//! local transcription backends (Whisper and transcribe.cpp).

struct SplitToken<'a> {
    raw: &'a str,
    prefix: &'a str,
    core: &'a str,
    suffix: &'a str,
    core_lower: String,
    alnum_lower: String,
}

#[derive(Debug, Clone)]
struct PhraseRule {
    tokens: Vec<String>,
    replacement: String,
    match_alnum: bool,
}

#[derive(Debug, Clone)]
struct CompoundRule {
    compact: String,
    replacement: String,
}

pub(crate) fn apply_dictionary_corrections(
    text: &str,
    hints: &[(String, Option<String>)],
) -> String {
    if text.trim().is_empty() || hints.is_empty() {
        return text.to_string();
    }

    let (phrase_rules, compound_rules) = compile_rules(hints);
    if phrase_rules.is_empty() && compound_rules.is_empty() {
        return text.to_string();
    }

    let words: Vec<&str> = text.split_whitespace().collect();
    let tokens: Vec<SplitToken<'_>> = words.iter().map(|word| split_token(word)).collect();
    let mut output = Vec::with_capacity(tokens.len());
    let mut index = 0usize;

    while index < tokens.len() {
        let mut best_match: Option<(usize, &str)> = None;

        // 1. Exact phrase / phonetic rules (sorted longest-first).
        for rule in &phrase_rules {
            let span = rule.tokens.len();
            if index + span > tokens.len() {
                continue;
            }
            if best_match.is_some_and(|(best_span, _)| best_span >= span) {
                continue;
            }
            if span > 1 && !span_is_contiguous(&tokens, index, span) {
                continue;
            }
            let matched =
                tokens[index..index + span]
                    .iter()
                    .zip(&rule.tokens)
                    .all(|(token, expected)| {
                        if rule.match_alnum {
                            !token.alnum_lower.is_empty() && token.alnum_lower == *expected
                        } else {
                            !token.core_lower.is_empty() && token.core_lower == *expected
                        }
                    });
            if matched {
                best_match = Some((span, rule.replacement.as_str()));
            }
        }

        // 2. Compound / camelCase / punctuated single-word rules (1..=3 tokens).
        if !compound_rules.is_empty() {
            for span in (1..=3usize).rev() {
                if index + span > tokens.len() {
                    continue;
                }
                if best_match.is_some_and(|(best_span, _)| best_span >= span) {
                    continue;
                }
                if span > 1 && !span_is_contiguous(&tokens, index, span) {
                    continue;
                }
                if tokens[index..index + span]
                    .iter()
                    .any(|token| token.alnum_lower.is_empty())
                {
                    continue;
                }
                let combined: String = tokens[index..index + span]
                    .iter()
                    .map(|token| token.alnum_lower.as_str())
                    .collect();
                if let Some(rule) = compound_rules.iter().find(|rule| rule.compact == combined) {
                    best_match = Some((span, rule.replacement.as_str()));
                    break;
                }
            }
        }

        if let Some((span, replacement)) = best_match {
            let first = &tokens[index];
            let last = &tokens[index + span - 1];
            let rendered = preserve_sentence_initial_case(
                replacement,
                first.core,
                is_sentence_start(&tokens, index),
            );
            output.push(format!("{}{}{}", first.prefix, rendered, last.suffix));
            index += span;
        } else {
            output.push(tokens[index].raw.to_string());
            index += 1;
        }
    }

    output.join(" ")
}

fn compile_rules(hints: &[(String, Option<String>)]) -> (Vec<PhraseRule>, Vec<CompoundRule>) {
    let mut phrase_rules = Vec::new();
    let mut compound_rules = Vec::new();

    for (raw_word, raw_phonetic) in hints {
        let word = raw_word.trim();
        if word.is_empty() {
            continue;
        }

        let word_parts: Vec<String> = word
            .split_whitespace()
            .map(|part| split_token(part).core_lower)
            .filter(|part| !part.is_empty())
            .collect();
        if !word_parts.is_empty() {
            phrase_rules.push(PhraseRule {
                tokens: word_parts,
                replacement: word.to_string(),
                match_alnum: false,
            });
        }

        if is_compound_dictionary_word(word) {
            let compact = alnum_lower(word);
            if compact.len() >= 4 {
                compound_rules.push(CompoundRule {
                    compact,
                    replacement: word.to_string(),
                });
            }
        }

        if let Some(phonetic) = raw_phonetic
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            // Match both whitespace-delimited ("ax-ee-us flow" -> ["axeeus", "flow"])
            // and hyphen-split ("ax-ee-us flow" -> ["ax", "ee", "us", "flow"]).
            let ws_tokens: Vec<String> = phonetic
                .split_whitespace()
                .map(alnum_lower)
                .filter(|part| !part.is_empty())
                .collect();
            if !ws_tokens.is_empty() {
                phrase_rules.push(PhraseRule {
                    tokens: ws_tokens.clone(),
                    replacement: word.to_string(),
                    match_alnum: true,
                });
            }

            let split_tokens: Vec<String> = phonetic
                .split(|ch: char| ch.is_whitespace() || matches!(ch, '-' | '–' | '—'))
                .map(alnum_lower)
                .filter(|part| !part.is_empty())
                .collect();
            if !split_tokens.is_empty() && split_tokens != ws_tokens {
                phrase_rules.push(PhraseRule {
                    tokens: split_tokens,
                    replacement: word.to_string(),
                    match_alnum: true,
                });
            }
        }
    }

    phrase_rules.sort_by(|left, right| right.tokens.len().cmp(&left.tokens.len()));
    (phrase_rules, compound_rules)
}

fn is_compound_dictionary_word(word: &str) -> bool {
    if word.split_whitespace().count() != 1 {
        return false;
    }
    let has_internal_upper = word.chars().skip(1).any(char::is_uppercase);
    let has_internal_separator = word
        .chars()
        .any(|ch| matches!(ch, '.' | '-' | '_' | '/' | '+'));
    has_internal_upper || has_internal_separator
}

fn is_leading_punct(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '"' | '\'' | '“' | '‘' | '«')
}

fn is_trailing_punct(ch: char) -> bool {
    matches!(
        ch,
        '.' | ',' | '!' | '?' | ';' | ':' | ')' | ']' | '}' | '"' | '\'' | '”' | '’' | '»' | '…'
    )
}

fn split_token(raw: &str) -> SplitToken<'_> {
    let without_prefix = raw.trim_start_matches(is_leading_punct);
    let prefix_len = raw.len() - without_prefix.len();
    let core = without_prefix.trim_end_matches(is_trailing_punct);
    let suffix = &without_prefix[core.len()..];
    SplitToken {
        raw,
        prefix: &raw[..prefix_len],
        core,
        suffix,
        core_lower: core.to_lowercase(),
        alnum_lower: alnum_lower(core),
    }
}

fn alnum_lower(text: &str) -> String {
    text.chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn span_is_contiguous(tokens: &[SplitToken<'_>], start: usize, span: usize) -> bool {
    for offset in 0..span {
        let token = &tokens[start + offset];
        if offset > 0 && !token.prefix.is_empty() {
            return false;
        }
        if offset + 1 < span && !token.suffix.is_empty() {
            return false;
        }
    }
    true
}

fn is_sentence_start(tokens: &[SplitToken<'_>], index: usize) -> bool {
    index == 0 || tokens[index - 1].suffix.contains(['.', '!', '?'])
}

fn preserve_sentence_initial_case(
    replacement: &str,
    original_first: &str,
    sentence_start: bool,
) -> String {
    let replacement_is_all_lower = !replacement.chars().any(char::is_uppercase);
    if sentence_start && replacement_is_all_lower && original_first.starts_with(char::is_uppercase)
    {
        let mut chars = replacement.chars();
        match chars.next() {
            Some(first) => first.to_uppercase().chain(chars).collect(),
            None => String::new(),
        }
    } else {
        replacement.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_casing_and_preserves_punctuation() {
        let hints = vec![
            ("Origin Speak".to_string(), None),
            ("PostgreSQL".to_string(), None),
        ];
        assert_eq!(
            apply_dictionary_corrections("I use origin speak with postgresql, daily.", &hints),
            "I use Origin Speak with PostgreSQL, daily."
        );
    }

    #[test]
    fn applies_explicit_phonetic_hints_on_word_boundaries() {
        let hints = vec![
            ("AxiusFlow".to_string(), Some("access flow".to_string())),
            ("Rithmic".to_string(), Some("rhythmic".to_string())),
        ];
        assert_eq!(
            apply_dictionary_corrections("Deploy access flow to rhythmic servers.", &hints),
            "Deploy AxiusFlow to Rithmic servers."
        );
    }

    #[test]
    fn joins_compound_and_camelcase_dictionary_words() {
        let hints = vec![
            ("AxiusFlow".to_string(), None),
            ("llama.cpp".to_string(), None),
        ];
        assert_eq!(
            apply_dictionary_corrections("We built axius flow on llama cpp.", &hints),
            "We built AxiusFlow on llama.cpp."
        );
    }

    #[test]
    fn does_not_mutate_substrings_or_cross_punctuation() {
        let hints = vec![("AxiusFlow".to_string(), Some("access flow".to_string()))];
        assert_eq!(
            apply_dictionary_corrections("We need access. Flow stays separate.", &hints),
            "We need access. Flow stays separate."
        );
        assert_eq!(
            apply_dictionary_corrections("inaccessible workflow", &hints),
            "inaccessible workflow"
        );
    }

    #[test]
    fn preserves_sentence_start_cap_for_all_lowercase_dictionary_entries() {
        let hints = vec![("rust".to_string(), None)];
        assert_eq!(
            apply_dictionary_corrections("Rust is fast.", &hints),
            "Rust is fast."
        );
    }
}
