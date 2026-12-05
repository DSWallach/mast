//! T15 review: a cited message authorizes only the directive lifetime it
//! actually asks for. `directive_lifetime_set` checks the cited text (or the
//! quoted excerpt) names the same level and the same value (or a clear), and
//! refuses an unrelated or ambiguous message so the coordinator asks David.

use mast_proto::directives::DirectiveLifetimeLevel;

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// What the caller wants to write, checked against David's words.
pub(super) struct LifetimeRequest {
    pub level: DirectiveLifetimeLevel,
    /// `None` clears the level.
    pub lifetime_ms: Option<i64>,
}

fn tokens(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

fn number_word(token: &str) -> Option<i64> {
    Some(match token {
        "a" | "an" | "one" => 1,
        "two" => 2,
        "three" => 3,
        "four" => 4,
        "five" => 5,
        "six" => 6,
        "seven" => 7,
        "eight" => 8,
        "nine" => 9,
        "ten" => 10,
        "eleven" => 11,
        "twelve" => 12,
        "fourteen" => 14,
        "fifteen" => 15,
        "eighteen" => 18,
        "twenty" => 20,
        "thirty" => 30,
        "sixty" => 60,
        "ninety" => 90,
        _ => token.parse().ok().filter(|n: &i64| *n > 0)?,
    })
}

fn unit_ms(token: &str) -> Option<i64> {
    Some(match token {
        "h" | "hr" | "hrs" | "hour" | "hours" => HOUR_MS,
        "d" | "day" | "days" => DAY_MS,
        "w" | "wk" | "wks" | "week" | "weeks" => 7 * DAY_MS,
        "fortnight" | "fortnights" => 14 * DAY_MS,
        "month" | "months" => 30 * DAY_MS,
        _ => return None,
    })
}

/// Every duration the text names, in milliseconds: "14 days", "two weeks",
/// "48h", "a fortnight", "twenty four hours".
pub(super) fn durations(text: &str) -> Vec<i64> {
    let tokens = tokens(text);
    let mut found = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let token = &tokens[i];
        // A glued "48h" / "14d" / "2w".
        if let Some(split) = token.find(|c: char| !c.is_ascii_digit())
            && split > 0
            && let (Ok(n), Some(unit)) = (token[..split].parse::<i64>(), unit_ms(&token[split..]))
        {
            found.push(n.saturating_mul(unit));
            i += 1;
            continue;
        }
        if let Some(mut n) = number_word(token) {
            let mut j = i + 1;
            // "twenty four", "a couple of".
            if n == 20 && let Some(extra) = tokens.get(j).and_then(|t| number_word(t)).filter(|e| *e < 10) {
                n += extra;
                j += 1;
            }
            if n == 1 && tokens.get(j).is_some_and(|t| t == "couple") {
                n = 2;
                j += 1;
            }
            if tokens.get(j).is_some_and(|t| t == "of") {
                j += 1;
            }
            if let Some(unit) = tokens.get(j).and_then(|t| unit_ms(t)) {
                found.push(n.saturating_mul(unit));
                i = j + 1;
                continue;
            }
        } else if token == "fortnight" {
            found.push(14 * DAY_MS);
        }
        i += 1;
    }
    found
}

fn levels_named(text: &str) -> Vec<DirectiveLifetimeLevel> {
    let tokens = tokens(text);
    let mut global = false;
    let mut space = false;
    let mut item = false;
    for (i, token) in tokens.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| tokens[p].as_str());
        match token.as_str() {
            "global" | "globally" | "everywhere" => global = true,
            "space" | "spaces" if matches!(prev, Some("all" | "every" | "across" | "each")) => global = true,
            "space" | "spaces" => space = true,
            "item" | "items" | "ticket" | "tickets" | "task" | "tasks" | "subtree" => item = true,
            _ => {}
        }
    }
    let mut levels = Vec::new();
    if global {
        levels.push(DirectiveLifetimeLevel::Global);
    }
    if space {
        levels.push(DirectiveLifetimeLevel::Space);
    }
    if item {
        levels.push(DirectiveLifetimeLevel::Item);
    }
    levels
}

fn asks_to_clear(text: &str) -> bool {
    let tokens = tokens(text);
    tokens.iter().enumerate().any(|(i, t)| {
        matches!(t.as_str(), "clear" | "reset" | "default" | "inherit" | "unset" | "remove")
            || (t == "back" && tokens.get(i + 1).is_some_and(|n| n == "to"))
    })
}

fn level_name(level: DirectiveLifetimeLevel) -> &'static str {
    match level {
        DirectiveLifetimeLevel::Global => "global",
        DirectiveLifetimeLevel::Space => "Space",
        DirectiveLifetimeLevel::Item => "item",
    }
}

fn duration_label(ms: i64) -> String {
    if ms % DAY_MS == 0 {
        format!("{} d", ms / DAY_MS)
    } else {
        format!("{} h", ms / HOUR_MS)
    }
}

/// Ok when `evidence` (the cited message, or the quoted excerpt of it) asks
/// for exactly this request; otherwise the reason it does not.
pub(super) fn check_lifetime_citation(evidence: &str, request: &LifetimeRequest) -> Result<(), String> {
    const ASK: &str = "ask David to confirm the level and the lifetime in one message, or quote the exact words with sourceExcerpt";
    let levels = levels_named(evidence);
    if !levels.contains(&request.level) {
        return Err(format!(
            "the cited message does not ask for the {} lifetime; {ASK}",
            level_name(request.level)
        ));
    }
    if levels.len() > 1 {
        return Err(format!("the cited message names more than one level; {ASK}"));
    }
    let named = durations(evidence);
    match request.lifetime_ms {
        None if !asks_to_clear(evidence) => Err(format!("the cited message does not ask to clear the lifetime; {ASK}")),
        None => Ok(()),
        Some(ms) if !named.contains(&ms) => Err(format!(
            "the cited message does not ask for {}; {ASK}",
            duration_label(ms)
        )),
        Some(ms) if named.iter().any(|n| *n != ms) => {
            Err(format!("the cited message names more than one lifetime; {ASK}"))
        }
        Some(_) => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(level: DirectiveLifetimeLevel, ms: i64) -> LifetimeRequest {
        LifetimeRequest { level, lifetime_ms: Some(ms) }
    }

    #[test]
    fn reads_the_durations_david_writes() {
        assert_eq!(durations("Make directives last two weeks in this Space."), vec![14 * DAY_MS]);
        assert_eq!(durations("48h globally"), vec![48 * HOUR_MS]);
        assert_eq!(durations("a fortnight"), vec![14 * DAY_MS]);
        assert_eq!(durations("twenty four hours"), vec![24 * HOUR_MS]);
        assert_eq!(durations("a couple of days"), vec![2 * DAY_MS]);
        assert_eq!(durations("3 days, not 7 days"), vec![3 * DAY_MS, 7 * DAY_MS]);
        assert!(durations("Ship the release today").is_empty());
    }

    #[test]
    fn the_matching_request_passes() {
        let space = DirectiveLifetimeLevel::Space;
        assert!(check_lifetime_citation("Make directives last two weeks in this Space.", &set(space, 14 * DAY_MS)).is_ok());
        assert!(check_lifetime_citation("Directives everywhere: 48 hours", &set(DirectiveLifetimeLevel::Global, 2 * DAY_MS)).is_ok());
        assert!(check_lifetime_citation("Give this ticket 3 days", &set(DirectiveLifetimeLevel::Item, 3 * DAY_MS)).is_ok());
        let clear = LifetimeRequest { level: space, lifetime_ms: None };
        assert!(check_lifetime_citation("Reset this Space's directive lifetime", &clear).is_ok());
    }

    #[test]
    fn an_unrelated_message_authorizes_nothing() {
        let err = check_lifetime_citation("Looks good, ship it.", &set(DirectiveLifetimeLevel::Global, HOUR_MS)).unwrap_err();
        assert!(err.contains("does not ask for the global lifetime"), "{err}");
    }

    #[test]
    fn a_mismatched_level_or_value_is_refused() {
        let asked = "Make directives last two weeks in this Space.";
        let wrong_level = check_lifetime_citation(asked, &set(DirectiveLifetimeLevel::Global, 14 * DAY_MS)).unwrap_err();
        assert!(wrong_level.contains("global lifetime"), "{wrong_level}");
        let wrong_value = check_lifetime_citation(asked, &set(DirectiveLifetimeLevel::Space, HOUR_MS)).unwrap_err();
        assert!(wrong_value.contains("does not ask for 1 h"), "{wrong_value}");
        let not_a_clear =
            check_lifetime_citation(asked, &LifetimeRequest { level: DirectiveLifetimeLevel::Space, lifetime_ms: None }).unwrap_err();
        assert!(not_a_clear.contains("does not ask to clear"), "{not_a_clear}");
    }

    #[test]
    fn an_ambiguous_message_needs_confirmation() {
        let two_levels = "This Space gets 3 days and this item gets 5 days";
        assert!(check_lifetime_citation(two_levels, &set(DirectiveLifetimeLevel::Space, 3 * DAY_MS))
            .unwrap_err()
            .contains("more than one level"));
        let two_values = "Space directives: 3 days or maybe 5 days";
        assert!(check_lifetime_citation(two_values, &set(DirectiveLifetimeLevel::Space, 3 * DAY_MS))
            .unwrap_err()
            .contains("more than one lifetime"));
        let no_level = "Directives should last 3 days.";
        assert!(check_lifetime_citation(no_level, &set(DirectiveLifetimeLevel::Space, 3 * DAY_MS)).is_err());
    }
}
