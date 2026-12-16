//! What a polished answer must not do to the words themselves, whatever the
//! words are: break a contraction ("I't"), write something that isn't a word
//! ("cirlining"), or leave out part of what was said. Each check works from
//! how English is put together and from the dictation it is compared with;
//! none knows any particular mistake.
//!
//! A rejected answer costs little (the rules text is typed instead), but a
//! check that fires on good answers would quietly turn polish off, so each one
//! lets anything doubtful through.

use super::{ALLOWED_ADDITIONS, NUMBER_WORDS};
use crate::text::chars::{edit_distance, skeleton};
use crate::text::lexicon::stems;
use std::collections::HashSet;

/// Tells whether a lowercase word (straight apostrophes) is a known word.
pub type KnownWord<'a> = &'a dyn Fn(&str) -> bool;

// ============================================================================
// Tokens
// ============================================================================

fn is_apostrophe(c: char) -> bool {
    matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{02BC}')
}

/// A run of letters, digits and apostrophes.
#[derive(Debug, Clone)]
struct Token {
    /// Lowercase, with straight apostrophes.
    text: String,
    /// `text` without the apostrophes around it (the ones inside stay).
    core: String,
    /// `core` without any apostrophe.
    bare: String,
    /// Written with a capital where a sentence doesn't start: a name, usually.
    is_name: bool,
    /// Its place among the text's tokens.
    at: usize,
    /// Nothing but space (or an end of the text) on that side.
    space_before: bool,
    space_after: bool,
}

fn tokens(text: &str) -> Vec<Token> {
    let chars: Vec<char> = text.chars().collect();
    let in_token = |c: char| c.is_alphanumeric() || is_apostrophe(c);
    let mut out = Vec::new();
    let mut sentence_start = true;
    let mut i = 0;
    while i < chars.len() {
        if !in_token(chars[i]) {
            sentence_start |= matches!(chars[i], '.' | '?' | '!' | ':' | '\n' | '•' | '…');
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && in_token(chars[i]) {
            i += 1;
        }
        let raw = &chars[start..i];
        let text: String = raw
            .iter()
            .flat_map(|&c| if is_apostrophe(c) { '\'' } else { c }.to_lowercase())
            .collect();
        let core = text.trim_matches('\'').to_string();
        let first = raw.iter().copied().find(|c| c.is_alphanumeric());
        let numeral = !core.is_empty() && core.chars().all(char::is_numeric);
        out.push(Token {
            bare: core.replace('\'', ""),
            is_name: !sentence_start && first.is_some_and(char::is_uppercase),
            at: out.len(),
            space_before: start == 0 || chars[start - 1].is_whitespace(),
            space_after: i == chars.len() || chars[i].is_whitespace(),
            text,
            core,
        });
        // A list number ("1. Item") leaves the next word first in its line.
        sentence_start = sentence_start && numeral;
    }
    out
}

/// The dictation and the word hints, as the checks look words up in them.
pub(super) struct Said {
    tokens: Vec<Token>,
    /// Every spoken or hinted word, with and without its apostrophes.
    words: HashSet<String>,
    /// The same words without capitals or accents.
    folded: HashSet<String>,
    /// Base forms of those words ("websocket" for "websockets").
    bases: HashSet<String>,
    /// Neighbouring words written as one ("time out" → "timeout").
    joined: HashSet<String>,
}

impl Said {
    pub(super) fn new(input: &str, hints: &[String]) -> Self {
        let spoken = tokens(input);
        let mut said = Self {
            tokens: Vec::new(),
            words: HashSet::new(),
            folded: HashSet::new(),
            bases: HashSet::new(),
            joined: HashSet::new(),
        };
        said.add(&spoken);
        for hint in hints {
            said.add(&tokens(hint));
        }
        said.tokens = spoken;
        said
    }

    fn add(&mut self, phrase: &[Token]) {
        for token in phrase {
            for form in [&token.text, &token.core, &token.bare] {
                self.words.insert(form.clone());
            }
            self.folded.insert(fold(&token.bare));
            self.bases.extend(stems(&token.bare));
        }
        for size in 2..=3 {
            for neighbours in phrase.windows(size) {
                let joined: String = neighbours.iter().map(|t| t.bare.as_str()).collect();
                self.joined.insert(joined);
            }
        }
    }

    /// The word was spoken or hinted, as it is or in another form of it.
    fn covers(&self, word: &str) -> bool {
        let fits = |w: &str| {
            self.words.contains(w)
                || self.folded.contains(&fold(w))
                || self.bases.contains(w)
                || self.joined.contains(w)
        };
        fits(word) || stems(word).iter().any(|s| fits(s))
    }

    /// The word is a spoken one with a letter or so wrong ("exponentally").
    fn has_near_miss(&self, word: &str) -> bool {
        self.tokens.iter().any(|t| is_slip(word, &t.bare))
    }
}

/// Whether one is the other with a letter or so wrong.
fn is_slip(a: &str, b: &str) -> bool {
    let (a_len, b_len) = (a.chars().count(), b.chars().count());
    let slips = (a_len.min(b_len) / 4).max(1);
    a_len.abs_diff(b_len) <= slips && edit_distance(a, b) <= slips
}

fn fold(word: &str) -> String {
    skeleton(word).into_iter().collect()
}

// ============================================================================
// Contractions
// ============================================================================

/// What "n't" attaches to, as spelled in front of it ("ca" + "n't").
const TAKES_NOT: &[&str] = &[
    "ai", "am", "are", "ca", "could", "dare", "did", "do", "does", "had", "has", "have", "is",
    "may", "might", "must", "need", "ought", "sha", "should", "use", "used", "was", "were", "wo",
    "would",
];

const SUBJECT_PRONOUNS: &[&str] = &["i", "you", "he", "she", "it", "we", "they"];

/// Pronouns that are never followed by a bare apostrophe ("its'").
const CLOSED_PRONOUNS: &[&str] = &[
    "i", "you", "he", "she", "it", "we", "they", "me", "us", "its", "his", "hers", "ours", "yours",
    "theirs",
];

/// Words English shortens after an apostrophe, so never writes out there
/// ("can'not", "they'are").
const NEVER_AFTER_APOSTROPHE: &[&str] = &["not", "are", "is", "have", "had", "will", "would"];

/// The first contraction or apostrophe in `output` that can't be right and
/// that the speaker and the hints didn't write themselves.
pub(super) fn broken_contraction(output: &str, said: &Said) -> Option<String> {
    let mut quote_open = false;
    for token in tokens(output) {
        if !token.text.contains('\'') {
            continue;
        }
        let opens = token.text.starts_with('\'');
        let closes = token.text.ends_with('\'');
        let was_open = quote_open;
        if token.core.is_empty() {
            // A quote mark by itself: one that touches something on one side
            // opens or closes a quotation, one adrift between words is a slip.
            let adrift = token.space_before && token.space_after;
            if adrift && !was_open && !said.words.contains(&token.text) {
                return Some(token.text);
            }
            quote_open = token.space_before && !token.space_after;
            continue;
        }
        quote_open = if closes { false } else { was_open || opens };
        // Only exempt an apostrophe-bearing token when the speaker or hints
        // wrote it with its apostrophe verbatim (not when bare `report` was said
        // and the model appended a dangling apostrophe `report'`).
        if said.words.contains(&token.text) {
            continue;
        }
        let dangling = closes && !opens && !was_open;
        if !is_well_joined(&token.core)
            || (dangling && !may_end_in_apostrophe(&token.core))
            || (opens && matches!(token.core.as_str(), "nt" | "re" | "ve" | "ll"))
        {
            return Some(token.text);
        }
    }
    None
}

/// The contractions in `output` of words that were said, or that may be added
/// anyway ("i'm", "it's", "haven't"), written without their apostrophes.
pub(super) fn contractions_of_said(output: &str, said: &Said) -> HashSet<String> {
    tokens(output)
        .into_iter()
        .filter(|token| {
            let base = without_endings(&token.core);
            base != token.core
                && is_well_joined(&token.core)
                && (said.words.contains(base) || ALLOWED_ADDITIONS.contains(&base))
        })
        .map(|token| token.bare)
        .collect()
}

/// Every apostrophe inside `word` joins two parts that can be joined: an
/// English ending ("she's", "couldn't've"), an elision ("l'eau", "qu'il",
/// "y'all") or a name ("O'Brien").
fn is_well_joined(word: &str) -> bool {
    let parts: Vec<&str> = word.split('\'').collect();
    parts.windows(2).enumerate().all(|(i, pair)| {
        let (left, right) = (pair[0], pair[1]);
        match right {
            "" => false,
            "t" => left
                .strip_suffix('n')
                .is_some_and(|verb| TAKES_NOT.contains(&verb)),
            "m" => left == "i",
            "s" => !matches!(left, "you" | "we" | "they"),
            "re" => !matches!(left, "i" | "he" | "she" | "it"),
            "ve" => !matches!(left, "he" | "she" | "it"),
            "d" | "ll" => true,
            // "rock'n'roll", and "zo'n" in Dutch.
            "n" => i + 2 < parts.len() || left.chars().count() > 1,
            _ if right.chars().all(char::is_numeric) => true,
            _ => {
                !SUBJECT_PRONOUNS.contains(&left)
                    && !NEVER_AFTER_APOSTROPHE.contains(&right)
                    && right.chars().any(may_be_vowel)
            }
        }
    })
}

/// A vowel, or a letter outside English that may be one.
fn may_be_vowel(c: char) -> bool {
    !c.is_ascii() || "aeiouy".contains(c)
}

/// Words that do end in an apostrophe: plural possessives ("the users'"),
/// dropped letters ("lookin'", "an'", "o'"), elisions cut off before the next
/// word ("qu'", "l'"), and measures ("5'").
fn may_end_in_apostrophe(word: &str) -> bool {
    if CLOSED_PRONOUNS.contains(&word) {
        return false;
    }
    let letters = word.chars().count();
    !word.is_ascii()
        || letters <= 2
        || word.ends_with(['s', 'x', 'z'])
        || word.ends_with(|c: char| c.is_numeric())
        || word.ends_with("qu")
        || (letters > 3 && word.ends_with("in"))
}

// ============================================================================
// Words nobody said
// ============================================================================

/// The first word in `output` that isn't a word at all: not spoken or hinted
/// in any form, and not known.
pub(super) fn unknown_word(output: &str, said: &Said, is_known: KnownWord<'_>) -> Option<String> {
    tokens(output)
        .into_iter()
        .find(|token| !is_explained(token, said, is_known))
        .map(|token| token.core)
}

fn is_explained(token: &Token, said: &Said, is_known: KnownWord<'_>) -> bool {
    let bare = token.bare.as_str();
    if is_too_short_to_tell(bare)
        || bare.chars().any(char::is_numeric)
        || ALLOWED_ADDITIONS.contains(&bare)
        || NUMBER_WORDS.contains(&bare)
        || said.covers(bare)
    {
        return true;
    }
    let known = |w: &str| {
        is_known(w)
            || is_known(&fold(w))
            || stems(w).iter().any(|s| is_known(s))
            || (is_built_from_known(w, is_known) && !said.has_near_miss(w))
    };
    if is_known(&token.core) || (!token.core.contains('\'') && known(bare)) {
        return true;
    }
    // "customer's", "they'd've": the ending was checked as a contraction, so
    // what it is attached to decides.
    let base = without_endings(&token.core);
    base != token.core
        && (is_too_short_to_tell(base) || said.covers(&base.replace('\'', "")) || known(base))
}

/// `word` without its contracted endings ("customer" for "customer's").
fn without_endings(word: &str) -> &str {
    let mut base = word;
    while let Some(shorter) = ["n't", "'s", "'m", "'re", "'ve", "'ll", "'d"]
        .iter()
        .find_map(|ending| base.strip_suffix(ending))
        .filter(|shorter| !shorter.is_empty())
    {
        base = shorter;
    }
    base
}

/// Word endings, longest first, with what may stand in their place in the
/// word they are added to: "verified" from "verify", "prioritize" from
/// "priority", "coordination" from "coordinate".
const ENDINGS: &[(&str, &[&str])] = &[
    ("ization", &["", "e", "y"]),
    ("isation", &["", "e", "y"]),
    ("ability", &["", "e"]),
    ("iness", &["y"]),
    ("ation", &["", "e", "ate"]),
    ("ment", &[""]),
    ("able", &["", "e"]),
    ("ible", &["", "e"]),
    ("ically", &["ic"]),
    ("ally", &["al"]),
    ("less", &[""]),
    ("ship", &[""]),
    ("iest", &["y"]),
    ("ist", &["", "y"]),
    ("ism", &["", "y"]),
    ("ize", &["", "e", "y"]),
    ("ise", &["", "e", "y"]),
    ("ion", &["", "e"]),
    ("ity", &["", "e"]),
    ("ive", &["", "e", "ion"]),
    ("ous", &["", "e"]),
    ("ful", &[""]),
    ("ied", &["y"]),
    ("ier", &["y"]),
    ("ily", &["y"]),
    ("al", &["", "e"]),
    ("or", &["", "e"]),
];
const BEGINNINGS: &[&str] = &[
    "anti", "auto", "co", "de", "dis", "in", "inter", "micro", "mis", "multi", "non", "pre", "re",
    "semi", "sub", "un",
];

/// A word the list lacks but that is put together regularly from ones it has:
/// "desktop", "misconfigured", "prioritized", "verified". No list has all of
/// these.
fn is_built_from_known(word: &str, is_known: KnownWord<'_>) -> bool {
    /// Shorter parts are found in almost any run of letters.
    const SHORTEST_PART: usize = 4;
    const SHORTEST_COMPOUND_PART: usize = 3;
    if !word.is_ascii() {
        return false;
    }
    let known = |part: &str| part.len() >= SHORTEST_PART && is_known(part);
    let derived = |word: &str| {
        ENDINGS.iter().any(|(ending, originals)| {
            word.strip_suffix(ending)
                .filter(|base| base.len() >= SHORTEST_PART)
                .is_some_and(|base| {
                    originals
                        .iter()
                        .any(|original| known(&format!("{base}{original}")))
                })
        })
    };
    let prefixed = |word: &str| {
        BEGINNINGS
            .iter()
            .filter_map(|beginning| word.strip_prefix(beginning))
            .any(|rest| known(rest) || derived(rest))
    };
    let compound = |word: &str| {
        (SHORTEST_COMPOUND_PART..=word.len().saturating_sub(SHORTEST_COMPOUND_PART)).any(|at| {
            let right = &word[at..];
            // "-ally" is an adverb suffix, not a compound with the noun "ally" ("exponentally").
            right != "ally" && is_known(&word[..at]) && is_known(right)
        })
    };
    if derived(word) || prefixed(word) || compound(word) {
        return true;
    }
    // Only chain inflectional stems (-s/-es/-ed/-ing) into derivation/compounding,
    // never adverbial "-ly" into "-al" (which would license "exponent" + "al" + "ly").
    let skip_al_from_ly = word.ends_with("ly");
    stems(word).into_iter().any(|stem| {
        let derived_ok = !(skip_al_from_ly && stem.ends_with("al")) && derived(&stem);
        derived_ok || prefixed(&stem) || compound(&stem)
    })
}

/// Abbreviations ("FAQ", "kg", "Mbps") that no word list tells from a slip.
fn is_too_short_to_tell(word: &str) -> bool {
    let letters = word.chars().count();
    letters <= 3 || (letters == 4 && !word.chars().any(may_be_vowel))
}

// ============================================================================
// Words left out
// ============================================================================

/// Words that hold a sentence together rather than say something.
const FUNCTION_WORDS: &[&str] = &[
    "a", "about", "above", "after", "again", "against", "all", "along", "also", "although", "am",
    "among", "an", "and", "another", "any", "are", "around", "as", "at", "be", "because", "been",
    "before", "being", "below", "between", "both", "but", "by", "can", "cannot", "could", "did",
    "do", "does", "doing", "done", "down", "during", "each", "either", "else", "even", "ever",
    "every", "few", "for", "from", "had", "has", "have", "having", "he", "her", "here", "hers",
    "him", "his", "how", "i", "if", "in", "into", "is", "it", "its", "may", "me", "might", "mine",
    "more", "most", "much", "must", "my", "neither", "no", "nor", "not", "now", "of", "off", "on",
    "once", "only", "onto", "or", "other", "our", "ours", "out", "over", "own", "per", "same",
    "shall", "she", "should", "since", "so", "some", "such", "than", "that", "the", "their",
    "theirs", "them", "then", "there", "these", "they", "this", "those", "though", "through", "to",
    "too", "under", "until", "up", "upon", "us", "very", "via", "was", "we", "were", "what",
    "when", "where", "whether", "which", "while", "who", "whom", "whose", "why", "will", "with",
    "within", "without", "would", "yet", "you", "your", "yours",
];

/// Words people think aloud with ("okay so basically what I want to say is"),
/// which cleaning up may drop without losing anything.
const THINKING_ALOUD: &[&str] = &[
    "alright",
    "anyway",
    "anyways",
    "cause",
    "course",
    "fine",
    "gonna",
    "good",
    "gotta",
    "great",
    "guess",
    "hello",
    "just",
    "kind",
    "kinda",
    "know",
    "like",
    "little",
    "look",
    "lots",
    "mean",
    "okay",
    "please",
    "pretty",
    "quite",
    "right",
    "said",
    "saying",
    "says",
    "some",
    "something",
    "somewhat",
    "sort",
    "sorta",
    "still",
    "stuff",
    "sure",
    "tell",
    "thank",
    "thanks",
    "thing",
    "things",
    "think",
    "thinking",
    "trying",
    "wanna",
    "want",
    "wanted",
    "well",
    "whatever",
    "yeah",
];

/// Spoken symbols and punctuation, which come out as the symbol itself.
const SPOKEN_SYMBOLS: &[&str] = &[
    "ampersand",
    "asterisk",
    "bracket",
    "brackets",
    "bullet",
    "cent",
    "cents",
    "colon",
    "comma",
    "dash",
    "degree",
    "degrees",
    "dollar",
    "dollars",
    "dot",
    "equals",
    "euro",
    "euros",
    "exclamation",
    "hashtag",
    "hyphen",
    "line",
    "mark",
    "minus",
    "naira",
    "number",
    "paragraph",
    "parenthesis",
    "percent",
    "period",
    "plus",
    "point",
    "pound",
    "pounds",
    "question",
    "quote",
    "semicolon",
    "slash",
    "times",
    "underscore",
    "unquote",
];

/// Signs that the speaker takes back what came before and says it again.
const CORRECTIONS: &[&[&str]] = &[
    &["wait"],
    &["sorry"],
    &["oops"],
    &["whoops"],
    &["correction"],
    &["i", "mean"],
    &["i", "meant"],
    &["make", "that"],
    &["scratch", "that"],
    &["strike", "that"],
    &["change", "that"],
];
/// Words that may be such a sign, or may just be part of the sentence.
const POSSIBLE_CORRECTIONS: &[&[&str]] = &[
    &["no"],
    &["nope"],
    &["actually"],
    &["instead"],
    &["rather"],
    &["scratch"],
    &["never", "mind"],
    &["let", "me", "rephrase"],
    &["in", "other", "words"],
];

/// Less of a text than this being function words means it may not be English,
/// so what it leaves out can't be judged.
const ENGLISH_FUNCTION_WORD_SHARE: f64 = 0.28;

/// Content words lost side by side before a clause counts as missing.
const CLAUSE_CONTENT_WORDS: usize = 2;

/// What `output` leaves out of the dictation: the content words of a clause
/// that is gone, a single name or unusual word, or the word the speaker
/// corrected another to. `None` when everything said is still there in some
/// form, was taken back by the speaker, or was put in other words. `is_known`
/// is given for English dictation; without it, only a text that reads as
/// English is judged.
pub(super) fn lost_words(
    output: &str,
    said: &Said,
    is_known: Option<KnownWord<'_>>,
) -> Option<Vec<String>> {
    let spoken = &said.tokens;
    if is_known.is_none() && !reads_as_english(spoken) {
        return None;
    }
    let written = tokens(output);
    let kept = Forms::of(&written);
    let spoken_content: Vec<usize> = spoken
        .iter()
        .enumerate()
        .filter(|(_, t)| is_content_word(t))
        .map(|(i, _)| i)
        .collect();
    if spoken_content.iter().all(|&i| kept.has(&spoken[i])) {
        return None;
    }
    let written_content: Vec<usize> = written
        .iter()
        .enumerate()
        .filter(|(_, t)| is_content_word(t))
        .map(|(i, _)| i)
        .collect();
    let heard = Forms::of(spoken);

    // Rightmost-biased LCS over content words aligns a repeated correction
    // ("send the report to Alice in sales, I mean send the report to Bob in sales"
    // → "Send the report to Bob in sales.") to the final copy, and scopes every
    // rewording ("report" → "summary") to the span where it actually occurred.
    let alignment =
        rightmost_content_alignment(spoken, &spoken_content, &written, &written_content);
    let mut anchored: Vec<Option<usize>> = vec![None; spoken_content.len()];
    for (si, wi) in alignment {
        anchored[si] = Some(wi);
    }

    let mut at = 0;
    while at < spoken_content.len() {
        let end = at + anchored[at..].iter().take_while(|a| a.is_none()).count();
        if end == at {
            at += 1;
            continue;
        }
        // Only words that truly vanished from the output (not merely reordered)
        // count as lost.
        let lost: Vec<usize> = (at..end)
            .map(|c| spoken_content[c])
            .filter(|&i| !kept.has(&spoken[i]))
            .collect();
        if lost.is_empty() {
            at = end;
            continue;
        }
        let from = if at == 0 {
            0
        } else {
            spoken_content[at - 1] + 1
        };
        let to = spoken_content.get(end).copied().unwrap_or(spoken.len());
        let span = &spoken[from..to];
        let corrected = end_of_last(CORRECTIONS, span).map(|i| from + i);
        let taken_back = end_of_last(POSSIBLE_CORRECTIONS, span)
            .map(|i| from + i)
            .max(corrected);
        let missing: Vec<&Token> = lost
            .iter()
            .filter(|&&i| taken_back.is_none_or(|said_again| i >= said_again))
            .map(|&i| &spoken[i])
            .collect();
        // "Tuesday, oh wait, Wednesday" with Tuesday kept and Wednesday gone.
        let keeps_the_mistake = at > 0 && corrected.is_some() && missing.len() == lost.len();

        // Count only rewordings that appear locally between the matching anchors
        // of this span, so a replacement elsewhere cannot mask a dropped clause.
        let w_from = if at == 0 {
            0
        } else {
            anchored[at - 1].map_or(0, |w| w + 1)
        };
        let w_to = anchored
            .get(end)
            .and_then(|&w| w)
            .unwrap_or(written_content.len());
        let local_put_another_way = if w_from <= w_to {
            distinct(
                written_content[w_from..w_to]
                    .iter()
                    .map(|&wi| &written[wi])
                    .filter(|t| !heard.has(t)),
            )
        } else {
            Vec::new()
        };

        at = end;
        let words = distinct(missing.iter().copied());
        if words.len() >= local_put_another_way.len() + CLAUSE_CONTENT_WORDS {
            return Some(words);
        }
        let replaced = missing
            .iter()
            .find(|t| article_stands_in(t, spoken, &written));
        if let Some(word) = replaced {
            return Some(vec![word.core.clone()]);
        }
        if local_put_another_way.is_empty() {
            let telling = |t: &&&Token| keeps_the_mistake || is_distinctive(t, is_known);
            if let Some(word) = missing.iter().find(telling) {
                return Some(vec![word.core.clone()]);
            }
        }
    }
    None
}

/// Longest common subsequence of content words, biased toward the rightmost
/// spoken match when a phrase repeats (e.g. a full-clause self-correction).
fn rightmost_content_alignment(
    spoken: &[Token],
    spoken_c: &[usize],
    written: &[Token],
    written_c: &[usize],
) -> Vec<(usize, usize)> {
    let m = spoken_c.len();
    let n = written_c.len();
    if m == 0 || n == 0 {
        return Vec::new();
    }
    let s_forms: Vec<Forms> = spoken_c
        .iter()
        .map(|&i| Forms::of(std::slice::from_ref(&spoken[i])))
        .collect();
    let mut dp = vec![vec![0usize; n + 1]; m + 1];
    for i in (0..m).rev() {
        for j in (0..n).rev() {
            let skip_s = dp[i + 1][j];
            let skip_w = dp[i][j + 1];
            let mut best = skip_s.max(skip_w);
            if s_forms[i].has(&written[written_c[j]]) {
                best = best.max(1 + dp[i + 1][j + 1]);
            }
            dp[i][j] = best;
        }
    }
    let mut pairs = Vec::with_capacity(dp[0][0]);
    let (mut i, mut j) = (0, 0);
    while i < m && j < n {
        // Prefer advancing `i` first when it preserves the optimal length so
        // repeated phrases align to their final spoken copy.
        if dp[i][j] == dp[i + 1][j] {
            i += 1;
        } else if s_forms[i].has(&written[written_c[j]]) && dp[i][j] == 1 + dp[i + 1][j + 1] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// Whether `output` has an article in exactly the place of `word`: "with
/// inkling today" turned into "with the today". Tidying up may drop a word and
/// may reword it, but it never swaps one that says something for one that
/// doesn't. The article that was already in front of the word doesn't count.
fn article_stands_in(word: &Token, spoken: &[Token], written: &[Token]) -> bool {
    // "a" and "an" are one article.
    let article = |t: Option<&Token>| match t.map(|t| t.bare.as_str()) {
        Some("a" | "an") => Some("a"),
        Some("the") => Some("the"),
        _ => None,
    };
    let bare = |t: Option<&Token>| t.map(|t| t.bare.clone());
    let at = word.at;
    let before = at.checked_sub(1).and_then(|i| spoken.get(i));
    let had = article(before);
    let before = if had.is_some() {
        at.checked_sub(2).and_then(|i| spoken.get(i))
    } else {
        before
    };
    let (before, after) = (bare(before), bare(spoken.get(at + 1)));
    written.iter().enumerate().any(|(i, t)| {
        let now = article(Some(t));
        now.is_some()
            && now != had
            && bare(i.checked_sub(1).and_then(|i| written.get(i))) == before
            && bare(written.get(i + 1)) == after
    })
}

fn distinct<'a>(tokens: impl Iterator<Item = &'a Token>) -> Vec<String> {
    let mut seen = HashSet::new();
    tokens
        .filter(|t| seen.insert(t.bare.as_str()))
        .map(|t| t.core.clone())
        .collect()
}

fn reads_as_english(text: &[Token]) -> bool {
    let function_words = text.iter().filter(|t| is_function_word(t)).count();
    function_words as f64 >= text.len() as f64 * ENGLISH_FUNCTION_WORD_SHARE
}

fn is_function_word(token: &Token) -> bool {
    FUNCTION_WORDS.contains(&token.bare.as_str())
        || FUNCTION_WORDS.contains(&without_endings(&token.core))
        || is_unmarked_contraction(&token.bare)
}

/// A contraction written without its apostrophe, as recognizers do
/// ("couldnt", "theyre").
fn is_unmarked_contraction(word: &str) -> bool {
    if let Some(verb) = word.strip_suffix("nt") {
        return TAKES_NOT.contains(&verb);
    }
    ["re", "ve", "ll", "d", "s", "m"].iter().any(|ending| {
        word.strip_suffix(ending).is_some_and(|base| {
            SUBJECT_PRONOUNS.contains(&base)
                || [
                    "that", "there", "what", "who", "here", "where", "how", "let",
                ]
                .contains(&base)
                || (*ending == "ve" && TAKES_NOT.contains(&base))
        })
    })
}

/// A word that says something: long enough to, and not a function word, a
/// number or symbol (written as digits and signs), a manner adverb or a word
/// people think aloud with.
fn is_content_word(token: &Token) -> bool {
    let word = without_endings(&token.core).replace('\'', "");
    let letters = word.chars().count();
    letters >= 4
        && word.chars().all(char::is_alphabetic)
        && !is_function_word(token)
        && !is_number_word(&word)
        && !is_drawn_out(&word)
        && !(letters > 5 && word.ends_with("ly"))
        && !THINKING_ALOUD.contains(&word.as_str())
        && !SPOKEN_SYMBOLS.contains(&word.as_str())
}

/// "seven", "seventh", "sevens", "twenties".
fn is_number_word(word: &str) -> bool {
    const ORDINALS: &[&str] = &["eighth", "ninth", "twelfth", "dozen", "double", "triple"];
    let listed = |w: &str| NUMBER_WORDS.contains(&w) || ORDINALS.contains(&w);
    listed(word)
        || word.strip_suffix("th").is_some_and(listed)
        || word.strip_suffix('s').is_some_and(listed)
        || word
            .strip_suffix("ies")
            .or_else(|| word.strip_suffix("ieth"))
            .is_some_and(|tens| listed(&format!("{tens}y")))
}

/// "ummmm", "hmmm", "sooo": a sound or a word held on to.
fn is_drawn_out(word: &str) -> bool {
    let chars: Vec<char> = word.chars().collect();
    chars.windows(3).any(|w| w[0] == w[1] && w[1] == w[2])
        || !chars.iter().any(|c| may_be_vowel(*c))
}

/// Where the last of `phrases` in `span` ends.
fn end_of_last(phrases: &[&[&str]], span: &[Token]) -> Option<usize> {
    phrases
        .iter()
        .filter_map(|phrase| {
            span.windows(phrase.len())
                .rposition(|w| w.iter().zip(*phrase).all(|(t, p)| t.bare == *p))
                .map(|start| start + phrase.len())
        })
        .max()
}

/// A word whose loss alone changes the meaning: a name, or one so unusual
/// that the word list doesn't have it.
fn is_distinctive(token: &Token, is_known: Option<KnownWord<'_>>) -> bool {
    token.is_name
        || is_known.is_some_and(|known| {
            let word = token.bare.as_str();
            !known(&token.core) && !known(word) && !is_built_from_known(word, known)
        })
}

/// The words of a text, to ask whether another text's word is among them in
/// any form.
struct Forms {
    words: HashSet<String>,
}

impl Forms {
    fn of(tokens: &[Token]) -> Self {
        let mut words = HashSet::new();
        for token in tokens {
            // "5km" says "km".
            let letters = token
                .core
                .trim_matches(|c: char| c.is_numeric())
                .to_string();
            let mut add = |w: &str| {
                if !w.is_empty() {
                    words.insert(w.to_string());
                }
            };
            add(&letters);
            add(&token.bare);
            add(&without_endings(&token.core).replace('\'', ""));
        }
        Self { words }
    }

    fn has(&self, token: &Token) -> bool {
        let word = without_endings(&token.core).replace('\'', "");
        if self.words.contains(&word) || self.words.contains(&token.bare) {
            return true;
        }
        let bases: HashSet<String> = stems(&word).into_iter().collect();
        self.words.iter().any(|other| {
            bases.contains(other)
                || stems(other).iter().any(|s| *s == word || bases.contains(s))
                || is_same_word(&word, other)
        })
    }
}

/// Two spellings or forms of one word: "organise" and "organize", "announce"
/// and "announcement", "timeout" in "time outs", "kilometres" and "km".
fn is_same_word(a: &str, b: &str) -> bool {
    let (short, long) = if a.chars().count() <= b.chars().count() {
        (a, b)
    } else {
        (b, a)
    };
    let (short_len, long_len) = (short.chars().count(), long.chars().count());
    if short_len < 4 {
        return is_abbreviation(short, long);
    }
    if long.starts_with(short) || long.ends_with(short) {
        return true;
    }
    let shared = short
        .chars()
        .zip(long.chars())
        .take_while(|(x, y)| x == y)
        .count();
    if shared >= 5 || (shared >= 4 && shared * 20 >= long_len * 11) {
        return true;
    }
    is_slip(short, long)
}

/// "km" for "kilometres", "hrs" for "hours": the same first letter, the rest
/// in order.
fn is_abbreviation(short: &str, long: &str) -> bool {
    let mut rest = long.chars();
    short.chars().count() >= 2
        && short.chars().next() == long.chars().next()
        && short.chars().all(|c| rest.any(|l| l == c))
        && !FUNCTION_WORDS.contains(&short)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::lexicon;

    fn broken(output: &str, input: &str, hints: &[&str]) -> Option<String> {
        let hints: Vec<String> = hints.iter().map(|h| h.to_string()).collect();
        broken_contraction(output, &Said::new(input, &hints))
    }

    fn unknown(output: &str, input: &str, hints: &[&str]) -> Option<String> {
        let hints: Vec<String> = hints.iter().map(|h| h.to_string()).collect();
        unknown_word(
            output,
            &Said::new(input, &hints),
            &lexicon::is_known_spelling,
        )
    }

    fn lost(output: &str, input: &str) -> Vec<String> {
        lost_words(
            output,
            &Said::new(input, &[]),
            Some(&lexicon::is_known_spelling),
        )
        .unwrap_or_default()
    }

    // ---- contractions ----

    #[test]
    fn contractions_english_has_are_fine() {
        for word in [
            "I'm",
            "I've",
            "I'll",
            "I'd",
            "you're",
            "he's",
            "she'd",
            "it'll",
            "we've",
            "they're",
            "that's",
            "there're",
            "let's",
            "who've",
            "don't",
            "doesn't",
            "can't",
            "won't",
            "shan't",
            "ain't",
            "aren't",
            "mightn't",
            "needn't",
            "couldn't've",
            "I'd've",
            "should've",
            "y'all",
            "y'all're",
            "o'clock",
            "ma'am",
            "o'er",
            "rock'n'roll",
            "Sarah's",
            "users'",
            "James'",
            "lookin'",
            "an'",
            "'em",
            "'til",
            "'90s",
            "90s'",
            "t's",
            "API's",
            "5'10",
        ] {
            let output = format!("We saw {word} today.");
            assert_eq!(broken(&output, "we saw it today", &[]), None, "{word}");
        }
    }

    #[test]
    fn elisions_and_names_are_fine() {
        for word in [
            "l'eau",
            "d'accord",
            "c'est",
            "j'ai",
            "qu'il",
            "qu'",
            "n'",
            "l'",
            "jusqu'à",
            "aujourd'hui",
            "s'il",
            "m'appelle",
            "dell'arte",
            "un'altra",
            "l'università",
            "O'Brien",
            "D'Angelo",
            "O'Brien's",
            "Qur'an",
            "L'Oréal",
            "п'ять",
            "foto's",
            "zo'n",
        ] {
            let output = format!("On dit {word} ici.");
            assert_eq!(broken(&output, "on dit ca ici", &[]), None, "{word}");
        }
    }

    #[test]
    fn impossible_contractions_are_caught() {
        for word in [
            "I't", "he't", "we'nt", "wen't", "do'nt", "have'nt", "I're", "he've", "it're", "we's",
            "you'm", "I'am", "they'are", "can'not", "hel't", "don''t", "I'", "we'", "don'",
            "couldn'", "its'", "report'",
        ] {
            let output = format!("So {word} ready today.");
            assert_eq!(
                broken(&output, "so it is ready today", &[]),
                Some(word.to_lowercase()),
                "{word}"
            );
        }
        // However the apostrophe is written.
        assert_eq!(
            broken("I\u{2019}t works.", "it works", &[]).as_deref(),
            Some("i't")
        );
        // An apostrophe or an ending on its own.
        assert!(broken("I don ' t know.", "i dont know", &[]).is_some());
        assert!(broken("We 've seen it.", "we have seen it", &[]).is_some());
    }

    #[test]
    fn apostrophes_the_speaker_or_a_hint_wrote_are_kept() {
        assert_eq!(broken("Ask I't about it.", "ask i't about it", &[]), None);
        assert_eq!(
            broken("Ask K'rt about it.", "ask kurt about it", &["K'rt"]),
            None
        );
        assert!(broken("Ask K'rt about it.", "ask kurt about it", &[]).is_some());
    }

    #[test]
    fn quotation_marks_are_not_dangling_apostrophes() {
        for output in [
            "He called it 'the report' again.",
            "Type 'yes' to go on.",
            "'We ship on Friday,' he said.",
            "She said 'ship the report'.",
        ] {
            assert_eq!(broken(output, "x", &[]), None, "{output}");
        }
    }

    // ---- words nobody said ----

    #[test]
    fn words_that_are_not_words_are_caught() {
        for (output, input, word) in [
            (
                "We finished the cirlining today.",
                "we finished the ceiling today",
                "cirlining",
            ),
            (
                "It backs off exponentally.",
                "it backs off exponentially",
                "exponentally",
            ),
            ("Brekfast is at nine.", "breakfast is at nine", "brekfast"),
        ] {
            assert_eq!(unknown(output, input, &[]).as_deref(), Some(word));
        }
    }

    #[test]
    fn said_hinted_and_real_words_pass() {
        for (output, input) in [
            // Said as they are, whatever they are.
            (
                "Ask Tematope about cirlining.",
                "ask tematope about cirlining",
            ),
            // Other forms of what was said.
            ("Tematope's websockets work.", "tematope websocket work"),
            ("Open the WebSocket.", "open the websockets"),
            (
                "Autosave after the timeout.",
                "auto save after the time out",
            ),
            (
                "Bring your résumé to the café.",
                "bring your resume to the cafe",
            ),
            // Real words and their inflections, in either spelling.
            ("I assume he prefers running.", "i think he likes to run"),
            ("The colour of the organisation.", "the look of the company"),
            (
                "It's kinda late, I gotta go.",
                "it is kind of late i have to go",
            ),
            // Ones the list lacks, put together from ones it has.
            (
                "The desktop shortcut is verified and prioritized.",
                "it is done",
            ),
            ("Accountability and coordination matter.", "it all matters"),
            (
                "The customer's order hasn't shipped.",
                "their order did not ship",
            ),
            // Abbreviations, numbers and units.
            (
                "The FAQ says 10km at 80 kph, 3rd of May.",
                "it says ten at eighty",
            ),
            ("Call at 5 p.m., e.g. today.", "call at five"),
        ] {
            assert_eq!(unknown(output, input, &[]), None, "{output}");
        }
        assert_eq!(
            unknown("We tested Arhbit.", "we tested orbit", &["Arhbit"]),
            None
        );
        assert!(unknown("We tested Arhbit.", "we tested orbit", &[]).is_some());
    }

    // ---- words left out ----

    #[test]
    fn a_dropped_clause_is_caught() {
        let input = "based on this now and the testing you have done, can you check whether the \
                     polish model is still dropping words at the start of a sentence";
        assert_eq!(
            lost(
                "Can you check whether the polish model is still dropping words at the start of a sentence?",
                input
            ),
            vec!["based", "testing"]
        );
        // In the middle and at the end too.
        assert_eq!(
            lost(
                "The migration finished last night. We can deploy on Friday.",
                "the migration finished last night the customer still reports errors we can deploy \
                 on friday"
            ),
            vec!["customer", "reports", "errors"]
        );
        assert_eq!(
            lost(
                "The meeting has been moved to Friday.",
                "translate this into french for me, the meeting has been moved to friday"
            ),
            vec!["translate", "french"]
        );
    }

    #[test]
    fn a_dropped_name_or_unusual_word_is_caught() {
        assert_eq!(
            lost(
                "Oyinbooke is the account holder.",
                "olanrewaju oyinbooke is the account holder"
            ),
            vec!["olanrewaju"]
        );
        assert_eq!(
            lost("Send it to before noon.", "Send it to Grace before noon"),
            vec!["grace"]
        );
        // An article can't stand in for a word that says something.
        assert_eq!(
            lost(
                "Can you run the tests with the before we ship?",
                "can you run the tests with inkling before we ship"
            ),
            vec!["inkling"]
        );
        assert_eq!(
            lost(
                "Do you have the of what went wrong?",
                "do you have an inkling of what went wrong"
            ),
            vec!["inkling"]
        );
    }

    #[test]
    fn a_self_correction_may_drop_what_was_taken_back_only() {
        for (output, input) in [
            (
                "Move the meeting to Wednesday.",
                "move the meeting to tuesday oh wait wednesday",
            ),
            (
                "Send it to Carol in sales.",
                "send it to bob and alice in marketing wait no send it to carol in sales",
            ),
            (
                "We're launching on the fifteenth.",
                "we're going to launch on the tenth, sorry, we're launching on the fifteenth",
            ),
            (
                "The invoice goes to the Paris office.",
                "the contract goes to the london team i mean the invoice goes to the paris office",
            ),
        ] {
            assert!(lost(output, input).is_empty(), "{output}");
        }
        // What it was corrected to has to be there.
        assert_eq!(
            lost(
                "Move the meeting to Tuesday.",
                "move the meeting to tuesday oh wait wednesday"
            ),
            vec!["wednesday"]
        );
    }

    #[test]
    fn tidying_up_loses_nothing() {
        for (output, input) in [
            (
                "Send the report tomorrow.",
                "um okay so basically what i'm trying to say is you know send the report tomorrow",
            ),
            (
                "The report is ready.",
                "the report the report is uhhh ready i guess",
            ),
            (
                "It costs $25 for 5 km, 20% off.",
                "it costs twenty five dollars for five kilometres twenty percent off",
            ),
            (
                "Use the local model for the announcement.",
                "utilise the local model to announce it",
            ),
            (
                "We are evaluating several options.",
                "we are currently in the process of evaluating several options",
            ),
            (
                "They're late and couldn't call.",
                "theyre late and couldnt call",
            ),
            ("The timeout is too short.", "the time out is too short"),
        ] {
            assert!(
                lost(output, input).is_empty(),
                "{output}: {:?}",
                lost(output, input)
            );
        }
    }

    #[test]
    fn without_a_word_list_only_english_is_judged() {
        let judged =
            |output: &str, input: &str| lost_words(output, &Said::new(input, &[]), None).is_some();
        assert!(judged(
            "Can you deploy it?",
            "based on the testing you have done can you deploy it"
        ));
        for (output, input) in [
            (
                "On peut livrer vendredi.",
                "en tenant compte des essais précédents on peut livrer la version vendredi",
            ),
            (
                "Wir liefern am Freitag.",
                "nach den letzten Tests und der Besprechung liefern wir am Freitag",
            ),
            (
                "We leveren op vrijdag.",
                "op basis van de laatste testen leveren we op vrijdag",
            ),
        ] {
            assert!(!judged(output, input), "{output}");
        }
    }

    #[test]
    fn review_regression_cases_are_handled_cleanly() {
        // Minor #1: dangling apostrophe on a spoken word (`report'`) is still caught.
        assert_eq!(
            broken("Send the report' today.", "send the report today", &[]).as_deref(),
            Some("report'")
        );
        // Important #6: irregular English inflections pass in both directions.
        for (output, input) in [
            ("The two women arrived.", "the two woman arrived"),
            ("My feet hurt today.", "my foots hurt today"),
            ("The meeting was held.", "the meeting was holded"),
            ("Put the knives away.", "put the knife away"),
        ] {
            assert_eq!(unknown(output, input, &[]), None, "{output}");
            assert!(lost(output, input).is_empty(), "{output}");
        }
        // Minor #2: garbled `exponentally` is rejected even without a near-miss in input.
        assert_eq!(
            unknown("It grows exponentally.", "it grows very quickly", &[]).as_deref(),
            Some("exponentally")
        );
        // Important #7: an unrelated replacement (`summary`) cannot mask an earlier dropped clause.
        assert_eq!(
            lost(
                "We need to send the summary today.",
                "the server failed and we need to send the report today"
            ),
            vec!["server", "failed"]
        );
        // Minor #3: full-clause self-correction with repeated trailing words (`in sales`) passes.
        assert!(lost(
            "Send the report to Bob in sales.",
            "send the report to Alice in sales I mean send the report to Bob in sales"
        )
        .is_empty());
    }
}
