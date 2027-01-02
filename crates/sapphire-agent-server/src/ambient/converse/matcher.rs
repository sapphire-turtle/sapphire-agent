//! Wake-name and end-phrase matching over STT transcripts.
//!
//! Matching runs on a normalised form (ASCII lowercase, half-width,
//! hiragana, no whitespace/punctuation); `rest` is cut from the original
//! text via a map from normalised chars back to source byte offsets.

const PUNCTUATION: &str = "、。,.!?！？・「」『』…~〜";

/// What [`match_wake`] found in a transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeMatch {
    /// The original text after the matched name, leading punctuation and
    /// whitespace trimmed. Empty for a name on its own.
    pub rest: String,
}

fn is_dropped(c: char) -> bool {
    c.is_whitespace() || PUNCTUATION.contains(c)
}

/// Normalise one char; `None` means drop it.
fn normalize_char(c: char) -> Option<char> {
    // Full-width ASCII (U+FF01–U+FF5E) → half-width, before the drop test so
    // that "，" style variants fold the same way as their ASCII form.
    let c = match c {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFF01 + 0x21).unwrap_or(c),
        _ => c,
    };
    if is_dropped(c) {
        return None;
    }
    Some(match c {
        // Katakana → hiragana (ー and the rest outside the range are kept).
        '\u{30A1}'..='\u{30F6}' => char::from_u32(c as u32 - 0x60).unwrap_or(c),
        _ => c.to_ascii_lowercase(),
    })
}

/// Normalised chars, each with the byte range of its source char.
fn normalize_mapped(s: &str) -> Vec<(char, usize, usize)> {
    s.char_indices()
        .filter_map(|(i, c)| normalize_char(c).map(|n| (n, i, i + c.len_utf8())))
        .collect()
}

/// Lowercase ASCII, full-width → half-width, katakana → hiragana, and drop
/// whitespace and punctuation. `ー` is kept: it is part of names.
pub fn normalize(s: &str) -> String {
    s.chars().filter_map(normalize_char).collect()
}

/// Find the earliest occurrence of any wake name in `text` (longest name
/// wins on a tie). `rest` is the original text after the matched span.
pub fn match_wake(text: &str, names: &[String]) -> Option<WakeMatch> {
    let mapped = normalize_mapped(text);
    let hay: Vec<char> = mapped.iter().map(|m| m.0).collect();
    let mut best: Option<(usize, usize)> = None; // (start, len) in normalised chars
    for name in names {
        let needle: Vec<char> = normalize(name).chars().collect();
        if needle.is_empty() || needle.len() > hay.len() {
            continue;
        }
        let Some(start) = hay
            .windows(needle.len())
            .position(|w| w == needle.as_slice())
        else {
            continue;
        };
        let better = match best {
            None => true,
            Some((bs, bl)) => start < bs || (start == bs && needle.len() > bl),
        };
        if better {
            best = Some((start, needle.len()));
        }
    }
    let (start, len) = best?;
    let end_byte = mapped[start + len - 1].2;
    let rest = text[end_byte..]
        .trim_start_matches(|c| normalize_char(c).is_none())
        .to_string();
    Some(WakeMatch { rest })
}

/// Whether the normalised `text` contains any normalised end phrase.
pub fn contains_end_phrase(text: &str, phrases: &[String]) -> bool {
    let text = normalize(text);
    phrases.iter().any(|p| {
        let p = normalize(p);
        !p.is_empty() && text.contains(&p)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn name_alone_matches_with_empty_rest() {
        let m = match_wake("サフィーナ。", &names(&["さふぃーな"])).unwrap();
        assert_eq!(m.rest, "");
    }

    #[test]
    fn name_and_request_in_one_breath() {
        let m = match_wake("ねえサフィーナ、明日の予定は？", &names(&["さふぃーな"])).unwrap();
        assert_eq!(m.rest, "明日の予定は？");
    }

    #[test]
    fn romaji_and_width_variants() {
        let m = match_wake("Ｓａｐｈｉｎａ, what time is it", &names(&["saphina"])).unwrap();
        assert_eq!(m.rest, "what time is it");
    }

    #[test]
    fn mid_sentence_mention_still_wakes_with_text_after() {
        let m = match_wake("サフィーナって名前いいよね", &names(&["さふぃーな"])).unwrap();
        assert_eq!(m.rest, "って名前いいよね");
    }

    #[test]
    fn fullwidth_punctuation_is_trimmed_from_rest() {
        let n = names(&["さふぃーな", "saphina"]);
        assert_eq!(match_wake("サフィーナ，", &n).unwrap().rest, "");
        assert_eq!(match_wake("Saphina，what", &n).unwrap().rest, "what");
    }

    #[test]
    fn no_name_no_match() {
        assert!(match_wake("今日は晴れ", &names(&["さふぃーな"])).is_none());
        assert!(match_wake("さふぃーな", &[]).is_none());
    }

    #[test]
    fn earliest_of_several_names_wins() {
        let m = match_wake("さふぃーなさん", &names(&["さふぃ", "さふぃーな"])).unwrap();
        assert_eq!(m.rest, "さん");
        let m = match_wake("やあさふぃーな", &names(&["さふぃーな", "やあ"])).unwrap();
        assert_eq!(m.rest, "さふぃーな");
    }

    #[test]
    fn end_phrase_detected_with_punctuation() {
        let p = names(&["おしまい"]);
        assert!(contains_end_phrase("じゃあおしまい！", &p));
        assert!(contains_end_phrase("おしまいって何", &p));
        assert!(!contains_end_phrase("終わり", &p));
    }

    #[test]
    fn empty_names_or_phrases_never_match() {
        assert!(match_wake("なにか", &names(&["", "、"])).is_none());
        assert!(!contains_end_phrase("なにか", &names(&[""])));
    }
}
