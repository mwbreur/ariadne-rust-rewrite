//! Continuation-aware anchoring for the turn-start recall query.
//!
//! Ported from `ITERFORM/Ariadne` (`src/context/engine.cpp`, commit `f213e3e`, issue #88 / wave 12):
//! `trivial_prompt` and `continuation` share one normalizer, and `anchored_query` skips trivial or
//! continuation prior turns so a "continue"-style prompt still recalls the real question underneath.

use ariadne_core::Message;

/// Punctuation the normalizer strips from the tail of a reply (upstream `normalized_reply`).
const TRAILING_PUNCT: &str = " \t\r\n!?.:;,\"'~()[]{}<>*&^%$#@+=`";

/// Words that mean "carry on with the question already asked" (upstream `continuation`).
const CONTINUATIONS: &[&str] = &["continue", "do it", "next", "go ahead", "proceed", "weiter"];

/// Exact-match trivial replies (upstream `kTrivial` after `f213e3e` moved the continuation words out).
const TRIVIAL: &[&str] = &[
    "yes", "no", "ok", "okay", "sure", "thanks", "thank you", "y", "n", "yep", "nope", "yeah", "nah", "hi", "hey",
    "hello", "yo", "sup", "got it", "cool", "nice", "great", "done", "lgtm", "k",
];

/// Collapse whitespace runs to single spaces and trim (upstream `squash`).
pub fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip a prepended `<memory-context>...</memory-context>` block so an anchored lookup sees the
/// operator's words, not the recall that rode along last turn.
pub fn strip_memory_context(content: &str) -> &str {
    match content.find("</memory-context>") {
        Some(after) => content[after + "</memory-context>".len()..].trim(),
        None => content.trim(),
    }
}

/// Lowercase, squash and drop trailing punctuation — the one normalizer both checks share.
pub fn normalized_reply(text: &str) -> String {
    let mut t = squash(text).to_lowercase();
    while let Some(last) = t.chars().last() {
        if TRAILING_PUNCT.contains(last) {
            t.pop();
        } else {
            break;
        }
    }
    t
}

/// True when the reply is one of the fixed continuation phrases (upstream `continuation`).
pub fn continuation(text: &str) -> bool {
    let t = normalized_reply(text);
    CONTINUATIONS.contains(&t.as_str())
}

/// True when the prompt carries no lookup-worthy content (upstream `trivial_prompt`).
/// "/effort high" is a command; "/home/x/y fix it" is a question.
pub fn trivial_prompt(text: &str) -> bool {
    let t = normalized_reply(text);
    if t.is_empty() {
        return true;
    }
    if let Some(stripped) = t.strip_prefix('/') {
        let sp = t.find(char::is_whitespace);
        // Upstream: trivial unless a second slash appears AFTER the first space
        // (no space at all behaves as sp = len, so a second slash keeps it a question).
        return match stripped.find('/') {
            None => true,
            Some(second) => sp.is_some_and(|s| second + 1 > s),
        };
    }
    TRIVIAL.contains(&t.as_str())
}

/// Cut to at most `max` bytes on a char boundary (upstream `utf8_cut`).
pub fn utf8_cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The lookup query for this turn: the current prompt, anchored to the last substantive prior user
/// message when the prompt itself is short. Prior turns that are trivial ("ok") or continuations
/// ("continue", "weiter") are skipped: a continuation prior never anchors, and a short non-
/// continuation prior only anchors when the current prompt is not itself a continuation
/// (upstream `anchored_query`, post-`f213e3e`).
///
/// `prior` holds tape items oldest-first; the current prompt is not in it yet.
pub fn anchor_query(prior: &[Message], current_prompt: &str) -> String {
    let q = squash(strip_memory_context(current_prompt));
    if q.len() >= 40 {
        return q;
    }
    for item in prior.iter().rev() {
        if item.role != "user" {
            continue;
        }
        let previous = squash(strip_memory_context(&item.content));
        if previous.is_empty() || trivial_prompt(&previous) {
            continue;
        }
        if continuation(&previous) || (previous.len() < 40 && !continuation(&q)) {
            continue;
        }
        return format!("{}\n{}", utf8_cut(&previous, 300), q);
    }
    q
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(content: &str) -> Message {
        Message::user(content)
    }

    #[test]
    fn normalizer_lowercases_and_strips_trailing_punctuation() {
        assert_eq!(normalized_reply("  Fix   The\tParser!!  "), "fix the parser");
        assert_eq!(normalized_reply("Continue..."), "continue");
    }

    #[test]
    fn continuation_covers_the_fixed_phrase_list() {
        for w in ["continue", "do it", "next", "go ahead", "proceed", "weiter", "CONTINUE.", "  next "] {
            assert!(continuation(w), "{w}");
        }
        assert!(!continuation("ok"));
        assert!(!continuation("fix the parser bug now please"));
    }

    #[test]
    fn trivial_prompt_keeps_the_post_f213e3e_word_list() {
        for w in ["yes", "ok", "okay", "thanks", "got it!", "done", "lgtm", "k", "", "   ", "hi"] {
            assert!(trivial_prompt(w), "{w:?}");
        }
        // The continuation words left kTrivial in f213e3e.
        for w in ["continue", "go ahead", "do it", "proceed", "next"] {
            assert!(!trivial_prompt(w), "{w}");
        }
    }

    #[test]
    fn slash_commands_are_trivial_but_slash_paths_are_questions() {
        assert!(trivial_prompt("/effort high"));
        assert!(trivial_prompt("/model"));
        assert!(!trivial_prompt("/home/x/y fix it"));
    }

    #[test]
    fn long_current_prompt_is_returned_squashed() {
        let long = "the tape windowing drops reasoning at epoch boundaries and we must fix that";
        assert_eq!(anchor_query(&[], long), long);
    }

    #[test]
    fn short_prompt_anchors_to_the_last_substantive_prior_user_turn() {
        let prior = vec![
            user("ok"),
            user("the recall floor must not drop score-zero rows from the catalogue"),
            user("continue"),
        ];
        assert_eq!(
            anchor_query(&prior, "next"),
            "the recall floor must not drop score-zero rows from the catalogue\nnext"
        );
    }

    #[test]
    fn continuation_priors_are_always_skipped() {
        let prior = vec![user("continue")];
        assert_eq!(anchor_query(&prior, "and now?"), "and now?");
        // Even when q is itself a continuation, the continuation prior never anchors.
        assert_eq!(anchor_query(&prior, "go ahead"), "go ahead");
    }

    #[test]
    fn short_non_continuation_priors_are_skipped() {
        let prior = vec![user("hm"), user("really?")];
        assert_eq!(anchor_query(&prior, "and then what happens next?"), "and then what happens next?");
    }

    #[test]
    fn memory_context_prefix_is_stripped_before_anchoring() {
        let prior = vec![user(
            "<memory-context>\n#42 [fact:port] the pod listens on 8080\n</memory-context>\n\nthe desktop snapshot needs a fresh capture_id every single time",
        )];
        assert_eq!(anchor_query(&prior, "ok?"), "the desktop snapshot needs a fresh capture_id every single time\nok?");
    }

    #[test]
    fn anchor_cuts_the_prior_to_300_bytes_on_a_char_boundary() {
        let long = format!("{}é{}", "a".repeat(299), "b".repeat(50));
        let anchored = anchor_query(&[user(&long)], "why");
        let head = anchored.split('\n').next().unwrap();
        assert!(head.len() <= 300);
        assert!(anchored.ends_with("\nwhy"));
    }

    #[test]
    fn system_and_tool_turns_never_anchor() {
        let prior = vec![
            Message::system("a very long system instruction that is definitely over forty bytes"),
        ];
        assert_eq!(anchor_query(&prior, "and the rest?"), "and the rest?");
    }
}