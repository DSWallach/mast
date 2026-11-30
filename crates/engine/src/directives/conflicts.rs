//! The deterministic conflict matcher (design §5.2). Nothing here calls a
//! model: it only finds candidates, and the agent (or the user) decides whether
//! a new directive supersedes or coexists with each one.
//!
//! A candidate is reported when:
//! - it has the same non-empty topic;
//! - the token Jaccard score of the two texts is at least
//!   [`JACCARD_THRESHOLD`]; or
//! - the texts share at least two subject words and state contradicting
//!   quantities (letter slots `a/b/c` against `a–f`, or `cap 3` against
//!   `cap 2`). This last one is a hint only.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

pub const JACCARD_THRESHOLD: f64 = 0.35;
/// Shared subject words a quantity hint needs.
const MIN_SHARED_SUBJECT_WORDS: usize = 2;
/// Most conflicts returned.
pub const MAX_CONFLICTS: usize = 8;

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "with", "from", "that", "this", "are", "was", "were", "will", "not",
    "but", "all", "any", "each", "per", "only", "use", "its", "has", "have", "into", "onto",
    "than", "then", "when", "where", "which", "who", "what", "how", "our", "your", "their",
    "there", "here", "also", "after", "before", "until", "total", "can", "may", "must",
    "should", "does", "did", "done", "just", "more", "most", "less", "other", "one", "two",
    "three", "own", "via", "out", "off", "always", "never", "don", "instead",
];

/// Words a number next to them counts as a quantity of.
const QUANTITY_WORDS: &[&str] = &[
    "cap", "max", "maximum", "limit", "heavy", "job", "slot", "worker", "build", "parallel",
    "concurrent", "thread", "hour", "day", "minute", "chat", "review",
];

const NUMBER_WORDS: &[(&str, u64)] = &[
    ("one", 1), ("two", 2), ("three", 3), ("four", 4), ("five", 5), ("six", 6), ("seven", 7),
    ("eight", 8), ("nine", 9), ("ten", 10),
];

/// What the new text is compared against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CandidateKind {
    Directive,
    Instruction,
}

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: String,
    /// `D-n` for directives.
    pub label: Option<String>,
    pub kind: CandidateKind,
    pub text: String,
    pub topic: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Conflict {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub kind: CandidateKind,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Token Jaccard score, two decimals.
    pub score: f64,
    /// `topic`, `similar` and/or `quantities`.
    pub reasons: Vec<&'static str>,
}

fn normalize(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|c| match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            c => c,
        })
        .collect()
}

fn stem(word: &str) -> String {
    if word.len() > 3 && word.ends_with('s') && !word.ends_with("ss") {
        word[..word.len() - 1].to_owned()
    } else {
        word.to_owned()
    }
}

/// Lowercase alphanumeric words in order.
fn words(text: &str) -> Vec<String> {
    normalize(text)
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Subject tokens: alphabetic words of three or more letters, not stopwords,
/// with a plural `s` stripped.
pub fn tokens(text: &str) -> BTreeSet<String> {
    words(text)
        .into_iter()
        .filter(|w| w.chars().count() >= 3 && w.chars().all(char::is_alphabetic) && !STOPWORDS.contains(&w.as_str()))
        .map(|w| stem(&w))
        .filter(|w| !STOPWORDS.contains(&w.as_str()))
        .collect()
}

pub fn jaccard(a: &BTreeSet<String>, b: &BTreeSet<String>) -> f64 {
    let union = a.union(b).count();
    if union == 0 {
        return 0.0;
    }
    a.intersection(b).count() as f64 / union as f64
}

/// Letters named as slots: `a–f` ranges (at most 13 letters) and `a/b/c`
/// lists.
fn letter_slots(text: &str) -> BTreeSet<char> {
    let mut letters = BTreeSet::new();
    let text = normalize(text);
    for atom in text.split(|c: char| c.is_whitespace() || ",;:.()[]\"'`".contains(c)) {
        let chars: Vec<char> = atom.chars().collect();
        let single = |c: char| c.is_ascii_lowercase();
        if chars.len() == 3 && single(chars[0]) && chars[1] == '-' && single(chars[2]) {
            let (from, to) = (chars[0] as u8, chars[2] as u8);
            if from < to && to - from <= 12 {
                letters.extend((from..=to).map(char::from));
            }
        } else if chars.len() >= 3
            && chars.iter().enumerate().all(|(i, c)| if i % 2 == 0 { single(*c) } else { *c == '/' })
            && chars.len() % 2 == 1
        {
            letters.extend(chars.iter().step_by(2).copied());
        }
    }
    letters
}

/// Numbers next to a quantity word, by that word.
fn quantities(text: &str) -> BTreeMap<String, BTreeSet<u64>> {
    let words: Vec<String> = words(text);
    let mut found: BTreeMap<String, BTreeSet<u64>> = BTreeMap::new();
    for (i, word) in words.iter().enumerate() {
        let number = word.parse::<u64>().ok().or_else(|| {
            NUMBER_WORDS.iter().find(|(name, _)| name == word).map(|(_, n)| *n)
        });
        let Some(number) = number else { continue };
        for j in [i.checked_sub(1), Some(i + 1)].into_iter().flatten() {
            if let Some(neighbor) = words.get(j).map(|w| stem(w))
                && QUANTITY_WORDS.contains(&neighbor.as_str())
            {
                found.entry(neighbor).or_default().insert(number);
            }
        }
    }
    found
}

/// Whether two texts share subject words and state different quantities.
pub fn contradicting_quantities(a: &str, b: &str) -> bool {
    let shared = tokens(a).intersection(&tokens(b)).count();
    if shared < MIN_SHARED_SUBJECT_WORDS {
        return false;
    }
    let (la, lb) = (letter_slots(a), letter_slots(b));
    if !la.is_empty() && !lb.is_empty() && la != lb {
        return true;
    }
    let (qa, qb) = (quantities(a), quantities(b));
    qa.iter().any(|(word, numbers)| qb.get(word).is_some_and(|other| other != numbers))
}

/// Whether the user's cited words `evidence` state `directive`: at least two
/// subject words, at least half of the directive's subject words, and every
/// slot letter and quantity the directive states. `Err` says what is
/// missing. A bare "ok" or an agent's paraphrase with other numbers fails.
pub fn substantiates(evidence: &str, directive: &str) -> Result<(), &'static str> {
    let (said, wanted) = (tokens(evidence), tokens(directive));
    if wanted.len() < 2 {
        return Err("the directive names too few subject words to verify against the cited words");
    }
    if said.len() < 2 {
        return Err("the cited words are too short to state this directive");
    }
    let covered = wanted.intersection(&said).count();
    if covered < 2 || (covered as f64) < wanted.len() as f64 * MIN_COVERAGE {
        return Err("the cited words do not state this directive's text");
    }
    if negated(evidence) != negated(directive) {
        return Err("the cited words and this directive disagree on negation");
    }
    if !letter_slots(directive).is_subset(&letter_slots(evidence)) {
        return Err("the cited words do not state this directive's slots");
    }
    let stated = quantities(evidence);
    let quantities_stated = quantities(directive)
        .iter()
        .all(|(word, numbers)| stated.get(word).is_some_and(|said| numbers.is_subset(said)));
    if !quantities_stated {
        return Err("the cited words do not state this directive's quantities");
    }
    Ok(())
}

/// Share of a directive's subject words the cited words must name.
const MIN_COVERAGE: f64 = 0.75;

/// Words that turn a statement around. Contractions are split first, so
/// "don't" counts as "not".
const NEGATIONS: &[&str] = &["not", "never", "no", "without", "stop", "cannot", "nor", "none", "nothing"];

/// Whether `text` is phrased as a negation ("never push", "don't push").
fn negated(text: &str) -> bool {
    let expanded = normalize(text).replace('\u{2019}', "'").replace("n't", " not");
    words(&expanded).iter().any(|w| NEGATIONS.contains(&w.as_str()))
}

/// The candidates `text` (with `topic`) may conflict with, best first.
pub fn find_conflicts(text: &str, topic: &str, candidates: &[Candidate]) -> Vec<Conflict> {
    let own = tokens(text);
    let mut conflicts: Vec<Conflict> = candidates
        .iter()
        .filter_map(|candidate| {
            let score = jaccard(&own, &tokens(&candidate.text));
            let mut reasons = Vec::new();
            if !topic.is_empty() && candidate.topic.as_deref() == Some(topic) {
                reasons.push("topic");
            }
            if score >= JACCARD_THRESHOLD {
                reasons.push("similar");
            }
            if contradicting_quantities(text, &candidate.text) {
                reasons.push("quantities");
            }
            (!reasons.is_empty()).then(|| Conflict {
                id: candidate.id.clone(),
                label: candidate.label.clone(),
                kind: candidate.kind,
                text: candidate.text.clone(),
                topic: candidate.topic.clone(),
                score: (score * 100.0).round() / 100.0,
                reasons,
            })
        })
        .collect();
    conflicts.sort_by(|a, b| {
        let rank = |c: &Conflict| (c.reasons.contains(&"topic"), c.reasons.len());
        rank(b)
            .cmp(&rank(a))
            .then(b.score.total_cmp(&a.score))
            .then(a.id.cmp(&b.id))
    });
    conflicts.truncate(MAX_CONFLICTS);
    conflicts
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PM-007 as written in `project-memory.md` (case C2).
    const PM_007: &str = "Desktop Cargo jobs: `scripts/remote-cargo.sh start --admit desktop <slot worktree> <slot> <name> -- cargo ...` from the synced script at `.worktrees/v030-int-int1/scripts/`. The script is piped over ssh from the laptop (no copy on the desktop). One job per slot a/b/c, cap 3 total. Slot a is integration and the only slot with incremental. No `--device-serial` after the cutover. `--quiet-window` only for benchmarks after telling the Manager. Accepts a bare `cargo` command only.";
    /// The Space root slot rule (case C2).
    const SPACE_ROOT_SLOTS: &str = "Desktop slots a\u{2013}f; heavy cap 2 in a\u{2013}d, 1 in e/f.";

    fn candidate(id: &str, kind: CandidateKind, text: &str, topic: Option<&str>) -> Candidate {
        Candidate { id: id.into(), label: None, kind, text: text.into(), topic: topic.map(str::to_owned) }
    }

    #[test]
    fn pm_007_conflicts_with_the_space_root_slot_rule_both_ways() {
        let root = [candidate("root", CandidateKind::Instruction, SPACE_ROOT_SLOTS, None)];
        let found = find_conflicts(PM_007, "", &root);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, "root");
        assert!(found[0].reasons.contains(&"quantities"), "{found:?}");
        let memory = [candidate("pm-007", CandidateKind::Directive, PM_007, None)];
        let found = find_conflicts(SPACE_ROOT_SLOTS, "cargo.slots", &memory);
        assert_eq!(found.len(), 1);
        assert!(found[0].reasons.contains(&"quantities"));
    }

    #[test]
    fn letter_slots_and_capped_numbers_are_read() {
        assert_eq!(letter_slots("slots a/b/c, cap 3"), BTreeSet::from(['a', 'b', 'c']));
        assert_eq!(letter_slots(SPACE_ROOT_SLOTS), ('a'..='f').collect());
        assert!(letter_slots("e-mail the a-team").is_empty());
        assert_eq!(quantities("cap 3 total; one job per slot")["cap"], BTreeSet::from([3]));
        assert_eq!(quantities("2 heavy jobs")["heavy"], BTreeSet::from([2]));
        assert!(contradicting_quantities("Desktop slots cap 3", "desktop slots cap 2"));
        assert!(!contradicting_quantities("Desktop slots cap 3", "desktop slots cap 3"));
        // Quantities alone are not enough without shared subject words.
        assert!(!contradicting_quantities("Review cap 3", "Build cap 2"));
    }

    #[test]
    fn same_topic_and_similar_wording_are_reported_and_ranked() {
        let candidates = [
            candidate("unrelated", CandidateKind::Directive, "Item page uses option A", Some("item-page.layout")),
            candidate("similar", CandidateKind::Directive, "Never put agent names in commit messages", None),
            candidate("topic", CandidateKind::Directive, "Something else entirely", Some("commits.attribution")),
        ];
        let found = find_conflicts("Never put agent names in commit attribution", "commits.attribution", &candidates);
        let ids: Vec<&str> = found.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, vec!["topic", "similar"]);
        assert!(found[1].score >= JACCARD_THRESHOLD);
    }

    #[test]
    fn cited_words_must_state_the_directive() {
        let said = "Instead of a/b/c, desktop slots are a\u{2013}f now: heavy cap 2 in a\u{2013}d, 1 in e/f.";
        assert_eq!(substantiates(said, SPACE_ROOT_SLOTS), Ok(()));
        assert!(substantiates("ok", SPACE_ROOT_SLOTS).unwrap_err().contains("too short"));
        assert!(substantiates("Item page uses option A", SPACE_ROOT_SLOTS).unwrap_err().contains("text"));
        // A paraphrase with another quantity.
        let paraphrase = "Desktop slots a\u{2013}f; heavy cap 3 in a\u{2013}d, 1 in e/f.";
        assert!(substantiates(said, paraphrase).unwrap_err().contains("quantities"));
        let wider = "Desktop slots a\u{2013}h; heavy cap 2 in a\u{2013}d.";
        assert!(substantiates(said, wider).unwrap_err().contains("slots"));
        // Opposite polarity: "never" does not state "always", nor "don't" "do".
        assert!(substantiates("Never push to main directly", "Always push to main directly").unwrap_err().contains("negation"));
        assert!(substantiates("Don\u{2019}t push branches to main", "Push branches to main").unwrap_err().contains("negation"));
        assert_eq!(substantiates("Never push branches to main", "Never push branches to main directly"), Ok(()));
        // A directive with no subject words cannot be verified.
        assert!(substantiates("Use option A for the item page", "Do it.").unwrap_err().contains("too few"));
        // Half the words is no longer enough.
        assert!(substantiates("desktop slots", "desktop slots heavy jobs").unwrap_err().contains("text"));
    }

    #[test]
    fn unrelated_text_finds_nothing() {
        let candidates = [candidate("x", CandidateKind::Instruction, "Use Haiku 5.5 for housekeeping", None)];
        assert!(find_conflicts("Item page uses option A", "item-page.layout", &candidates).is_empty());
    }
}
