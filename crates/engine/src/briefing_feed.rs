//! Daily Briefing feed parser (design §6): turns one `Results:` report body
//! into a bounded [`FeedDigest`]. Pure: no I/O, no clock, no registry.
//!
//! The format is not mandatory. Anything the parser does not recognise stays
//! body text:
//! - an optional header in the first non-blank lines (§6.2) gives the status
//!   and coverage line;
//! - the headline is the first one to three lines after it, or the first list
//!   items under a leading heading (§6.3);
//! - a run is quiet when its body is one short line and nothing needs David
//!   (§6.4);
//! - asks come from a `Needs your call` style section, deduped against open
//!   Required Actions (§6.5);
//! - links are extracted, deduped by URL and classified (§6.6);
//! - the body is sanitised to an inline-HTML allowlist and safe URL schemes,
//!   then truncated on a block boundary to the D6 caps (§6.7).

use mast_proto::briefing::{
    ArtifactPin, BriefingEdition, FeedDigest, Link, LinkKind, ParsedAsk, ReportStatus, TaskRef,
    limits,
};
use sha2::{Digest, Sha256};

/// Appended where a body was cut.
pub const TRUNCATION_MARKER: &str = "… open the full report";

/// Inline HTML tags kept (without attributes).
const ALLOWED_TAGS: &[&str] = &["b", "strong", "i", "em", "code", "br", "s", "del", "sub", "sup", "kbd"];
/// Tags dropped together with their content.
const RAW_TEXT_TAGS: &[&str] = &["script", "style", "iframe", "noscript", "template", "textarea", "title"];
/// Headings that introduce asks (§6.5), compared lowercased.
const ASK_HEADINGS: &[&str] = &["needs your call", "needs you", "decisions needed", "questions for david"];

/// What the caller knows about the run besides its body.
#[derive(Debug, Clone, Default)]
pub struct ReportContext<'a> {
    pub task: Option<&'a TaskRef>,
    pub artifact: ArtifactPin,
    pub executing_device_id: String,
    /// The briefing's headline task gets the larger body cap.
    pub headline_task: bool,
    /// The binding's "Always show in full" switch (D10).
    pub always_full: bool,
    /// Titles of the task's open Required Actions: they suppress matching
    /// parsed asks and make the run not quiet.
    pub open_required_action_titles: &'a [String],
}

/// A parsed report: the digest plus whether the run is quiet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedReport {
    pub digest: FeedDigest,
    pub quiet: bool,
}

/// Parse one report body.
pub fn parse_report(body: &str, ctx: &ReportContext<'_>) -> ParsedReport {
    let (clean, links) = sanitize(body);
    let lines: Vec<&str> = clean.lines().collect();
    let header = parse_header(&lines);
    let rest = &lines[header.consumed..];
    let headline = cap_chars(&headline_lines(rest, header.lead_line.as_deref()), limits::MAX_HEADLINE_CHARS);

    let task_key = ctx.task.map(TaskRef::key).unwrap_or_default();
    let open_titles: Vec<String> =
        ctx.open_required_action_titles.iter().map(|t| normalize_title(t)).collect();
    let mut asks = parse_asks(&lines, &task_key);
    asks.retain(|ask| !open_titles.contains(&normalize_title(&ask.text)));
    asks.truncate(limits::MAX_ASKS);
    for ask in &mut asks {
        ask.text = cap_chars(&ask.text, limits::MAX_ASK_TEXT_CHARS);
        ask.detail = ask.detail.take().map(|d| cap_chars(&d, limits::MAX_ASK_DETAIL_CHARS));
    }

    let content_lines: Vec<&str> =
        rest.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
    let quiet = matches!(header.status, ReportStatus::Complete | ReportStatus::Unknown)
        && asks.is_empty()
        && open_titles.is_empty()
        && !ctx.always_full
        && content_lines.len() <= 1
        && content_lines.first().is_none_or(|l| l.chars().count() <= limits::MAX_QUIET_LINE_CHARS);

    let cap = if ctx.headline_task {
        limits::MAX_HEADLINE_BODY_BYTES
    } else {
        limits::MAX_DIGEST_BODY_BYTES
    };
    let (body_text, body_truncated) = truncate_blocks(clean.trim(), cap);
    let mut links = links;
    links.truncate(limits::MAX_LINKS);
    fit_meta(&mut asks, &mut links);

    // Structurally last: every text that is stored or synced passes the
    // safety step after all cutting and capping.
    for ask in &mut asks {
        ask.text = finish_markdown(&ask.text, 4 * limits::MAX_ASK_TEXT_CHARS);
        ask.detail = ask.detail.take().map(|d| finish_markdown(&d, 4 * limits::MAX_ASK_DETAIL_CHARS));
    }
    for link in &mut links {
        link.text = finish_markdown(&link.text, 4 * limits::MAX_LINK_TEXT_CHARS);
    }
    let body = (!body_text.is_empty()).then(|| finish_markdown(&body_text, cap));
    ParsedReport {
        digest: FeedDigest {
            artifact: ctx.artifact.clone(),
            status: header.status,
            coverage: header
                .coverage
                .map(|c| finish_markdown(&cap_chars(&c, limits::MAX_COVERAGE_CHARS), 4 * limits::MAX_COVERAGE_CHARS)),
            headline: finish_markdown(&headline, 4 * limits::MAX_HEADLINE_CHARS),
            asks,
            links,
            body,
            body_truncated,
            executing_device_id: ctx.executing_device_id.clone(),
        },
        quiet,
    }
}

/// The last step for any stored or synced text (body, headline, coverage,
/// asks, link text): callout markers made inert, then [`guarantee_safe`]. A
/// result over `max_bytes` (only possible after a fallback escaped it) is the
/// escaped text-only form cut to fit, which stays text-only at any cut.
pub fn finish_markdown(text: &str, max_bytes: usize) -> String {
    let out = guarantee_safe(neutralise_callouts(text));
    if out.len() <= max_bytes {
        return out;
    }
    let plain = escaped_plain(text);
    let mut end = max_bytes.min(plain.len());
    while !plain.is_char_boundary(end) {
        end -= 1;
    }
    let mut cut = plain[..end].to_string();
    // Never end on the first half of an escape pair.
    if cut.chars().rev().take_while(|c| *c == '\\').count() % 2 == 1 {
        cut.pop();
    }
    cut
}

/// Keep asks and links inside [`limits::MAX_DIGEST_META_BYTES`]: drop the
/// last links, then ask details (last first), then the last asks.
fn fit_meta(asks: &mut Vec<ParsedAsk>, links: &mut Vec<Link>) {
    let size = |asks: &Vec<ParsedAsk>, links: &Vec<Link>| {
        serde_json::to_vec(asks).map_or(0, |v| v.len()) + serde_json::to_vec(links).map_or(0, |v| v.len())
    };
    while size(asks, links) > limits::MAX_DIGEST_META_BYTES {
        if links.pop().is_some() {
            continue;
        }
        if let Some(ask) = asks.iter_mut().rev().find(|a| a.detail.is_some()) {
            ask.detail = None;
            continue;
        }
        if asks.pop().is_none() {
            break;
        }
    }
}

// ── Header (§6.2) ───────────────────────────────────────────────────────────

#[derive(Debug, Default)]
struct Header {
    status: ReportStatus,
    coverage: Option<String>,
    /// Lines consumed, counting from the top of the body.
    consumed: usize,
    /// An "All clear" / "Needs a look" lead line, which is also the headline.
    lead_line: Option<String>,
}

fn parse_header(lines: &[&str]) -> Header {
    let mut header = Header::default();
    let mut status_set = false;
    let mut seen = 0;
    let mut i = 0;
    while i < lines.len() && seen < 6 {
        let raw = lines[i];
        if raw.trim().is_empty() {
            i += 1;
            continue;
        }
        let bold = is_bold_line(raw);
        let plain = plain_text(raw);
        let lower = plain.to_lowercase();
        let first = seen == 0;
        seen += 1;
        if let Some(rest) = strip_prefix_ci(&plain, "status:") {
            let rest = rest.trim();
            let (word, reason) = split_status(rest);
            let status = match word.to_lowercase().as_str() {
                "complete" | "completed" => Some(ReportStatus::Complete),
                "partial" => Some(ReportStatus::Partial),
                "blocked" => Some(ReportStatus::Blocked),
                _ => None,
            };
            if let Some(status) = status {
                header.status = status;
                status_set = true;
                if !reason.is_empty() {
                    header.coverage = Some(reason.to_string());
                }
                i += 1;
                header.consumed = i;
                continue;
            }
            break;
        }
        if lower.starts_with("coverage") || lower.starts_with("partial coverage") {
            let gap = ["partial", "missing", "unavailable"].iter().any(|w| lower.contains(w));
            if !status_set {
                header.status = if gap { ReportStatus::Partial } else { ReportStatus::Complete };
                status_set = true;
            } else if gap && header.status == ReportStatus::Complete {
                header.status = ReportStatus::Partial;
            }
            if header.coverage.is_none() || bold {
                header.coverage = Some(plain.clone());
            }
            i += 1;
            header.consumed = i;
            continue;
        }
        if first && (lower.starts_with("all clear") || lower.starts_with("needs a look")) {
            header.status = if lower.starts_with("all clear") {
                ReportStatus::Complete
            } else {
                ReportStatus::Partial
            };
            header.lead_line = Some(plain.clone());
            i += 1;
            header.consumed = i;
            continue;
        }
        if strip_prefix_ci(&plain, "run:").is_some_and(|id| !id.trim().is_empty() && !id.trim().contains(' ')) {
            i += 1;
            header.consumed = i;
            continue;
        }
        if is_title_line(&plain) {
            i += 1;
            header.consumed = i;
            continue;
        }
        break;
    }
    header
}

/// `complete — reason`, `partial - reason`, `blocked: reason`, `partial (reason)`.
fn split_status(rest: &str) -> (&str, &str) {
    let end = rest.find(|c: char| !c.is_alphabetic()).unwrap_or(rest.len());
    let word = &rest[..end];
    let reason = rest[end..]
        .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '—' | '–' | '-' | ':' | ',' | '.' | '(' | ';'))
        .trim_end_matches(')')
        .trim();
    (word, reason)
}

/// `<TASK>, <YYYY-MM-DD>`.
fn is_title_line(plain: &str) -> bool {
    let Some((name, date)) = plain.rsplit_once(", ") else {
        return false;
    };
    let date = date.trim();
    !name.trim().is_empty()
        && name.chars().count() <= 120
        && date.len() == 10
        && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok()
}

fn is_bold_line(raw: &str) -> bool {
    let t = raw.trim_start().trim_start_matches('#').trim_start();
    t.starts_with("**") || t.starts_with("__") || {
        let lower = t.to_lowercase();
        lower.starts_with("<b>") || lower.starts_with("<strong>")
    }
}

fn strip_prefix_ci<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &text[prefix.len()..])
}

// ── Headline (§6.3) ─────────────────────────────────────────────────────────

fn headline_lines(rest: &[&str], lead: Option<&str>) -> String {
    // An "All clear" / "Needs a look" lead line is the whole headline.
    if let Some(lead) = lead {
        return lead.to_string();
    }
    let mut out: Vec<String> = Vec::new();
    let mut in_fence = false;
    let first_content = rest.iter().position(|l| !l.trim().is_empty());
    let starts_with_heading = first_content.is_some_and(|i| heading_level(rest[i]).is_some());
    if starts_with_heading {
        let start = first_content.unwrap_or(0);
        let top = heading_level(rest[start]).unwrap_or(1);
        for line in &rest[start + 1..] {
            if is_fence(line) {
                in_fence = !in_fence;
                continue;
            }
            if in_fence {
                continue;
            }
            if let Some(level) = heading_level(line)
                && level <= top
                && !out.is_empty()
            {
                break;
            }
            if list_item(line).is_some() {
                let text = plain_text(line);
                if !text.is_empty() {
                    out.push(text);
                }
                if out.len() == 3 {
                    break;
                }
            }
        }
        if !out.is_empty() {
            return out.join("\n");
        }
    }
    in_fence = false;
    for line in rest {
        if out.len() == 3 {
            break;
        }
        if is_fence(line) {
            in_fence = !in_fence;
            continue;
        }
        if in_fence || heading_level(line).is_some() {
            continue;
        }
        let text = plain_text(line);
        if !text.is_empty() {
            out.push(text);
        }
    }
    out.join("\n")
}

fn heading_level(line: &str) -> Option<usize> {
    let t = line.trim_start();
    if line.len() - t.len() > 3 {
        return None;
    }
    let level = t.chars().take_while(|c| *c == '#').count();
    ((1..=6).contains(&level) && t[level..].starts_with([' ', '\t'])).then_some(level)
}

fn heading_text(line: &str) -> String {
    let t = line.trim_start().trim_start_matches('#');
    plain_text(t.trim().trim_end_matches('#'))
}

/// The fence run (three or more backticks or tildes) when `line` opens a
/// fenced code block (CommonMark: up to three spaces of indent; a backtick
/// fence's info string may not contain a backtick).
fn fence_opener(line: &str) -> Option<String> {
    let t = line.trim_start();
    if line.len() - t.len() > 3 {
        return None;
    }
    let ch = t.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let run: String = t.chars().take_while(|c| *c == ch).collect();
    if run.len() < 3 || (ch == '`' && t[run.len()..].contains('`')) {
        return None;
    }
    Some(run)
}

/// Whether `line` closes a fence opened with `open`: the same character, at
/// least as many, nothing else on the line.
fn closes_fence(line: &str, open: &str) -> bool {
    let t = line.trim_start();
    let body = t.trim_end();
    let ch = open.chars().next().unwrap_or('`');
    line.len() - t.len() <= 3 && body.len() >= open.len() && body.chars().all(|c| c == ch)
}

/// Fence state after `line`, given the state before it.
fn step_fence(open: Option<String>, line: &str) -> Option<String> {
    match open {
        Some(run) if closes_fence(line, &run) => None,
        Some(run) => Some(run),
        None => fence_opener(line),
    }
}

fn is_fence(line: &str) -> bool {
    fence_opener(line).is_some()
}

/// `(indent, text after the marker)` for a list item line.
fn list_item(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start();
    let indent = line.len() - t.len();
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(marker) {
            return Some((indent, rest));
        }
    }
    let digits = t.chars().take_while(char::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        let after = &t[digits..];
        if let Some(rest) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            return Some((indent, rest));
        }
    }
    None
}

// ── Asks (§6.5) ─────────────────────────────────────────────────────────────

fn is_ask_heading(text: &str) -> bool {
    let lower = text.to_lowercase();
    let lower = lower.trim().trim_end_matches(':').trim();
    ASK_HEADINGS.iter().any(|h| {
        lower.strip_prefix(h).is_some_and(|rest| rest.chars().next().is_none_or(|c| !c.is_alphanumeric()))
    })
}

fn parse_asks(lines: &[&str], task_key: &str) -> Vec<ParsedAsk> {
    let mut asks = Vec::new();
    let mut in_fence = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if is_fence(line) {
            in_fence = !in_fence;
            i += 1;
            continue;
        }
        if in_fence {
            i += 1;
            continue;
        }
        let Some(level) = heading_level(line) else {
            i += 1;
            continue;
        };
        if !is_ask_heading(&heading_text(line)) {
            i += 1;
            continue;
        }
        // Collect the section until a heading of the same or higher level.
        let mut items: Vec<Vec<String>> = Vec::new();
        let mut top_indent: Option<usize> = None;
        let mut section_fence = false;
        i += 1;
        while i < lines.len() {
            let line = lines[i];
            if is_fence(line) {
                section_fence = !section_fence;
            }
            if !section_fence && heading_level(line).is_some_and(|l| l <= level) {
                break;
            }
            match list_item(line) {
                Some((indent, text)) if top_indent.is_none_or(|top| indent <= top) && !section_fence => {
                    top_indent = Some(top_indent.map_or(indent, |top| top.min(indent)));
                    items.push(vec![text.to_string()]);
                }
                _ => {
                    if let Some(item) = items.last_mut()
                        && !line.trim().is_empty()
                        && heading_level(line).is_none()
                    {
                        let text = list_item(line).map_or(line.trim(), |(_, t)| t);
                        item.push(text.to_string());
                    }
                }
            }
            i += 1;
        }
        for item in items {
            let text = plain_text(&item.join(" "));
            if text.is_empty() {
                continue;
            }
            let (title, detail) = split_first_sentence(&text);
            asks.push(ParsedAsk {
                key: ask_key(task_key, &title),
                text: title,
                detail,
            });
        }
    }
    asks
}

fn split_first_sentence(text: &str) -> (String, Option<String>) {
    let bytes = text.as_bytes();
    for (i, ch) in text.char_indices() {
        if matches!(ch, '.' | '?' | '!') && bytes.get(i + 1) == Some(&b' ') {
            let title = text[..=i].trim().to_string();
            let detail = text[i + 1..].trim();
            return (title, (!detail.is_empty()).then(|| detail.to_string()));
        }
    }
    (text.trim().to_string(), None)
}

/// Lowercased, whitespace-collapsed, trailing punctuation removed.
pub fn normalize_title(text: &str) -> String {
    let collapsed = plain_text(text).to_lowercase().split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.trim_end_matches(|c: char| c.is_ascii_punctuation()).trim().to_string()
}

/// `hash(task identity, normalised title)`, 16 hex characters.
pub fn ask_key(task_key: &str, title: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(task_key.as_bytes());
    hasher.update([0]);
    hasher.update(normalize_title(title).as_bytes());
    let digest = hasher.finalize();
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

// ── Links (§6.6) ────────────────────────────────────────────────────────────

/// Whether `url` uses a scheme the briefing may link to.
pub fn allowed_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    ["https://", "http://", "mast-artifact:"]
        .iter()
        .any(|scheme| lower.len() > scheme.len() && lower.starts_with(scheme))
}

/// A vetted URL as an inert link destination: whitespace, controls and the
/// characters that could end the destination or open new markup
/// (`()[]<>"'` backtick, backslash) are percent-encoded, so nothing after the
/// vetted scheme can be read as a second link. Call only on an allowed URL.
///
/// Encoding `[` and `]` deliberately breaks IPv6 literal hosts
/// (`https://[::1]/`): reports do not link to them, and keeping brackets live
/// in a destination is what let a second link through.
pub fn safe_dest(url: &str) -> String {
    let mut out = String::with_capacity(url.len());
    for ch in url.trim().chars() {
        if ch.is_whitespace() || ch.is_control() || matches!(ch, '(' | ')' | '[' | ']' | '<' | '>' | '"' | '\'' | '`' | '\\') {
            let mut buf = [0u8; 4];
            for b in ch.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("%{b:02X}"));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Link text that cannot close its label early: live `[` and `]` are
/// backslash-escaped, existing escapes are kept, and a trailing lone
/// backslash is doubled so it cannot escape the closing `]`.
fn safe_label(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => match chars.next() {
                Some(next) => {
                    out.push('\\');
                    out.push(next);
                }
                None => out.push_str("\\\\"),
            },
            '[' | ']' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// The inert destination for `url`, or `None` when its scheme is not allowed
/// or the encoded destination is over [`limits::MAX_URL_CHARS`].
pub fn vetted_dest(url: &str) -> Option<String> {
    if !allowed_url(url) {
        return None;
    }
    let dest = safe_dest(url);
    (dest.chars().count() <= limits::MAX_URL_CHARS).then_some(dest)
}

pub fn classify_link(url: &str) -> LinkKind {
    let lower = url.trim().to_ascii_lowercase();
    if lower.starts_with("mast-artifact:") {
        return LinkKind::Artifact;
    }
    let rest = lower.trim_start_matches("https://").trim_start_matches("http://");
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let path: Vec<&str> = rest.split(['?', '#']).next().unwrap_or("").split('/').skip(1).collect();
    if host == "github.com" && path.len() >= 4 {
        match path[2] {
            "pull" => return LinkKind::Pr,
            "issues" => return LinkKind::Issue,
            _ => {}
        }
    }
    if host == "linear.app" || host.ends_with(".linear.app") {
        return LinkKind::Ticket;
    }
    if host == "notion.so" || host.ends_with(".notion.so") || host.ends_with(".notion.site") {
        return LinkKind::Doc;
    }
    LinkKind::Other
}

#[derive(Default)]
struct Links(Vec<Link>);

impl Links {
    fn push(&mut self, text: &str, url: &str) {
        let Some(url) = vetted_dest(url) else {
            return;
        };
        if self.0.iter().any(|l| l.url == url) {
            return;
        }
        let text = cap_chars(&plain_text(text), limits::MAX_LINK_TEXT_CHARS);
        self.0.push(Link {
            text: if text.is_empty() { cap_chars(&url, limits::MAX_LINK_TEXT_CHARS) } else { text },
            kind: classify_link(&url),
            url,
        });
    }
}

// ── Sanitiser (§6.7) ────────────────────────────────────────────────────────

/// Sanitise a markdown-with-inline-HTML body and collect its links.
///
/// - Fenced code and inline code spans are copied verbatim.
/// - Allowlisted tags are kept without attributes; `<a href>` and
///   `<mention url>` become markdown links; raw-text tags (`script`,
///   `style`, `iframe`, …) are dropped with their content; every other tag is
///   dropped and its text kept; comments are dropped.
/// - Links and images whose URL is not `https`, `http` or `mast-artifact:`
///   become their plain text; images become links (no remote fetches).
pub fn sanitize(body: &str) -> (String, Vec<Link>) {
    let mut links = Links::default();
    let mut out = String::with_capacity(body.len());
    let mut text = String::new();
    let mut fence: Option<String> = None;
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let indent_ok = line.len() - trimmed.len() <= 3;
        if let Some(open) = &fence {
            out.push_str(line);
            if closes_fence(line, open) {
                fence = None;
            }
            continue;
        }
        if let Some(run) = fence_opener(line) {
            sanitize_text(&std::mem::take(&mut text), &mut out, &mut links);
            fence = Some(run);
            out.push_str(line);
            continue;
        }
        if is_unsafe_reference_definition(line) {
            continue;
        }
        text.push_str(&break_label_continuation(line));
    }
    sanitize_text(&text, &mut out, &mut links);
    let out = neutralise_callouts(&out);
    (guarantee_safe(out), links.0)
}

/// The final guarantee: the scanner's output if the renderer's parser finds
/// only allowed destinations, else the rebuild from that parser's events, else
/// (if even the rebuild fails the check) fully escaped text with no links.
fn guarantee_safe(out: String) -> String {
    if rendered_links_are_safe(&out) {
        return out;
    }
    let rebuilt = rebuild_safe(&out);
    if rendered_links_are_safe(&rebuilt) {
        return rebuilt;
    }
    escaped_plain(&out)
}

/// Escape the `[` of a `[!…]` callout marker (`> [!question]`, `> [!note]`)
/// at the start of a line after any blockquote markers, and right after the
/// marker of every block quote (including one opened mid-line, `- > [!q]`), so
/// the UI never re-parses report text as a question card or callout. Lines
/// inside fenced or indented code are left alone unless they open a quote: the
/// UI reads a quote's first source line as a card header even when it is code.
fn neutralise_callouts(markdown: &str) -> String {
    use pulldown_cmark::{Event, Parser, Tag};
    let after_markers = |from: usize| {
        let rest = &markdown[from..];
        from + rest.len() - rest.trim_start_matches(['>', ' ', '\t']).len()
    };
    let mut code: Vec<std::ops::Range<usize>> = Vec::new();
    let mut escape: Vec<usize> = Vec::new();
    for (event, range) in Parser::new_ext(markdown, md_options()).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(_)) => code.push(range),
            Event::Start(Tag::BlockQuote(_)) => escape.push(after_markers(range.start)),
            _ => {}
        }
    }
    let mut pos = 0;
    for line in markdown.split_inclusive('\n') {
        let at = after_markers(pos);
        if !code.iter().any(|r| r.contains(&at)) {
            escape.push(at);
        }
        pos += line.len();
    }
    escape.retain(|&at| markdown[at..].starts_with("[!"));
    escape.sort_unstable();
    escape.dedup();
    let mut out = String::with_capacity(markdown.len() + escape.len());
    let mut last = 0;
    for at in escape {
        out.push_str(&markdown[last..at]);
        out.push('\\');
        last = at;
    }
    out.push_str(&markdown[last..]);
    out
}

/// Text only, provably: leading indentation is dropped (no code blocks) and
/// every ASCII punctuation character is escaped, so no line can open a block
/// construct, a link, an autolink, inline HTML or an entity.
fn escaped_plain(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len() * 2);
    for line in markdown.lines() {
        escape_markdown(line.trim(), &mut out);
        out.push('\n');
    }
    out
}

/// The line after any blockquote and list-item markers, so definitions nested
/// in containers are seen too.
fn strip_containers(line: &str) -> &str {
    let mut t = line.trim_start();
    loop {
        if let Some(rest) = t.strip_prefix('>') {
            t = rest.trim_start();
            continue;
        }
        if let Some((_, rest)) = list_item(t)
            && rest.len() < t.len()
        {
            t = rest.trim_start();
            continue;
        }
        return t;
    }
}

/// The destination token after `]:`, without angle brackets.
fn definition_dest(after: &str) -> &str {
    let dest = after.split_whitespace().next().unwrap_or("");
    dest.trim_start_matches('<').trim_end_matches('>')
}

/// `[id]: javascript:…` reference definitions are dropped, including inside
/// blockquotes and list items. An empty destination continues on the next
/// line, so it is dropped as well.
fn is_unsafe_reference_definition(line: &str) -> bool {
    let t = strip_containers(line);
    if !t.starts_with('[') {
        return false;
    }
    let Some(close) = t.find("]:") else {
        return false;
    };
    let dest = definition_dest(&t[close + 2..]);
    dest.is_empty() || !allowed_url(dest)
}

/// A label opened on an earlier line (`[r` / `x]: javascript:…`) ends here
/// with no `[` before its `]:`. Escaping that `]` stops the line from closing a
/// definition label; the text looks the same.
fn break_label_continuation(line: &str) -> std::borrow::Cow<'_, str> {
    let t = strip_containers(line);
    let Some(close) = t.find("]:") else {
        return line.into();
    };
    let dest = definition_dest(&t[close + 2..]);
    if t[..close].contains('[') || (!dest.is_empty() && allowed_url(dest)) || t[..close].ends_with('\\') {
        return line.into();
    }
    let at = line.len() - t.len() + close;
    format!("{}\\{}", &line[..at], &line[at..]).into()
}

fn md_options() -> pulldown_cmark::Options {
    // The options the UI renderer uses (crates/ui/src/markdown/parser.rs).
    use pulldown_cmark::Options;
    Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS
}

/// Every link and image destination the renderer would produce, reference
/// definitions resolved and autolinks included.
pub fn rendered_destinations(markdown: &str) -> Vec<String> {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new_ext(markdown, md_options())
        .filter_map(|event| match event {
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => Some(dest_url.to_string()),
            _ => None,
        })
        .collect()
}

/// Backstop: whether every destination the renderer would see is allowed.
pub fn rendered_links_are_safe(markdown: &str) -> bool {
    rendered_destinations(markdown).iter().all(|d| allowed_url(d))
}

/// Escape every ASCII punctuation character, so text cannot form markup.
fn escape_markdown(text: &str, out: &mut String) {
    for ch in text.chars() {
        if ch.is_ascii_punctuation() {
            out.push('\\');
        }
        out.push(ch);
    }
}

/// Safe fallback when the backstop finds a disallowed destination: rebuild
/// the body from the renderer's own events as escaped text, keeping only links
/// whose destination is allowed. Inline HTML is dropped; structure is kept as
/// headings, list items, paragraphs, code and table rows.
fn rebuild_safe(markdown: &str) -> String {
    use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
    let mut out = String::new();
    // Per open link: the vetted destination, or `None` for text only.
    let mut open: Vec<Option<String>> = Vec::new();
    let mut in_code_block = false;
    for event in Parser::new_ext(markdown, md_options()) {
        match event {
            Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) => {
                let dest = vetted_dest(&dest_url);
                if dest.is_some() {
                    out.push('[');
                }
                open.push(dest);
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                if let Some(Some(dest)) = open.pop() {
                    out.push_str("](");
                    out.push_str(&dest);
                    out.push(')');
                }
            }
            Event::Start(Tag::Heading { level, .. }) => {
                out.push_str(&"#".repeat(level as usize));
                out.push(' ');
            }
            Event::Start(Tag::Item) => out.push_str("- "),
            Event::Start(Tag::CodeBlock(kind)) => {
                in_code_block = true;
                out.push_str("```");
                if let CodeBlockKind::Fenced(info) = kind {
                    out.push_str(info.split_whitespace().next().unwrap_or("").trim_matches('`'));
                }
                out.push('\n');
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code_block = false;
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str("```\n\n");
            }
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::BlockQuote(_)) => out.push_str("\n\n"),
            Event::End(TagEnd::Item | TagEnd::TableRow | TagEnd::TableHead) => out.push('\n'),
            Event::End(TagEnd::TableCell) => out.push_str(" · "),
            Event::Text(text) if in_code_block => out.push_str(&text.replace("```", "'''")),
            Event::Text(text) => escape_markdown(&text, &mut out),
            Event::Code(code) => {
                out.push_str("``");
                out.push(' ');
                out.push_str(&code.replace('`', "'"));
                out.push_str(" ``");
            }
            Event::SoftBreak | Event::HardBreak => out.push('\n'),
            Event::TaskListMarker(done) => out.push_str(if done { "[x] " } else { "[ ] " }),
            _ => {}
        }
    }
    out.trim_end().to_string() + "\n"
}

fn sanitize_text(text: &str, out: &mut String, links: &mut Links) {
    let mut open_links: Vec<(String, usize)> = Vec::new();
    let mut i = 0;
    let bytes = text.as_bytes();
    while i < text.len() {
        let rest = &text[i..];
        let c = bytes[i];
        if c == b'`' {
            let run = rest.bytes().take_while(|b| *b == b'`').count();
            let ticks = &rest[..run];
            // A code span ends at its paragraph: one that closes only after a
            // blank line is literal backticks, as the renderer sees it.
            if let Some(end) = find_backtick_run(until_blank_line(&rest[run..]), run) {
                let span = &rest[..run + end + run];
                out.push_str(span);
                i += span.len();
            } else {
                out.push_str(ticks);
                i += run;
            }
            continue;
        }
        if c == b'<' {
            if let Some(consumed) = handle_angle(rest, out, links, &mut open_links) {
                i += consumed;
                continue;
            }
            out.push('<');
            i += 1;
            continue;
        }
        if (c == b'[' || (c == b'!' && rest.as_bytes().get(1) == Some(&b'[')))
            && let Some(consumed) = handle_md_link(rest, out, links)
        {
            i += consumed;
            continue;
        }
        if (c == b'h' || c == b'H' || c == b'm') && at_word_start(text, i)
            && let Some(len) = bare_url_len(rest)
        {
            let url = &rest[..len];
            links.push(url, url);
            out.push_str(&vetted_dest(url).unwrap_or_default());
            i += len;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    for (url, start) in open_links.into_iter().rev() {
        close_html_link(out, &url, start, links);
    }
}

fn at_word_start(text: &str, i: usize) -> bool {
    i == 0 || text[..i].chars().next_back().is_some_and(|c| c.is_whitespace() || matches!(c, '(' | '"' | '\'' | '>' | '*' | '_'))
}

fn bare_url_len(rest: &str) -> Option<usize> {
    let lower: String = rest.chars().take(16).collect::<String>().to_ascii_lowercase();
    if !(lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mast-artifact:")) {
        return None;
    }
    let mut len = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '\'' | '`' | '[' | ']'))
        .unwrap_or(rest.len());
    // Trailing punctuation belongs to the sentence; a closing paren only when unbalanced.
    loop {
        let url = &rest[..len];
        let Some(last) = url.chars().next_back() else { break };
        let unbalanced_paren = last == ')' && url.matches('(').count() < url.matches(')').count();
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_') || unbalanced_paren {
            len -= last.len_utf8();
        } else {
            break;
        }
    }
    let url = &rest[..len];
    vetted_dest(url).is_some().then_some(len)
}

/// `text` up to the first blank line (blank after any container markers).
/// The first piece is the rest of the current line, never a blank line.
fn until_blank_line(text: &str) -> &str {
    let mut pos = 0;
    for line in text.split_inclusive('\n') {
        if pos > 0 && strip_containers(line).trim().is_empty() {
            return &text[..pos];
        }
        pos += line.len();
    }
    text
}

fn find_backtick_run(text: &str, run: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let n = bytes[i..].iter().take_while(|b| **b == b'`').count();
            if n == run {
                return Some(i);
            }
            i += n;
        } else {
            i += 1;
        }
    }
    None
}

/// Handle text starting with `<`. Returns the bytes consumed, or `None` when
/// it is not a tag, comment or autolink (the `<` is then literal).
fn handle_angle(rest: &str, out: &mut String, links: &mut Links, open_links: &mut Vec<(String, usize)>) -> Option<usize> {
    if rest.starts_with("<!--") {
        return Some(rest.find("-->").map_or(rest.len(), |e| e + 3));
    }
    // Autolink: <https://…>, <mast-artifact:…>; other schemes become text.
    let close = rest.find('>')?;
    let inner = &rest[1..close];
    if !inner.is_empty() && !inner.contains(char::is_whitespace) && inner.contains(':') && !inner.starts_with('/') {
        let scheme_ok = inner.find(':').is_some_and(|p| inner[..p].chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')));
        if scheme_ok {
            if let Some(dest) = vetted_dest(inner) {
                links.push(inner, inner);
                out.push('<');
                out.push_str(&dest);
                out.push('>');
            }
            return Some(close + 1);
        }
    }
    let (closing, body) = match inner.strip_prefix('/') {
        Some(b) => (true, b),
        None => (false, inner),
    };
    let name_len = body.find(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).unwrap_or(body.len());
    if name_len == 0 || !body.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let name = body[..name_len].to_ascii_lowercase();
    let attrs = &body[name_len..];
    let consumed = close + 1;
    if RAW_TEXT_TAGS.contains(&name.as_str()) {
        if closing {
            return Some(consumed);
        }
        let lower = rest.to_ascii_lowercase();
        let end_tag = format!("</{name}");
        return Some(match lower[consumed..].find(&end_tag) {
            Some(pos) => {
                let after = consumed + pos;
                rest[after..].find('>').map_or(rest.len(), |g| after + g + 1)
            }
            None => rest.len(),
        });
    }
    if ALLOWED_TAGS.contains(&name.as_str()) {
        if name == "br" {
            out.push_str("<br />");
        } else if closing {
            out.push_str(&format!("</{name}>"));
        } else {
            out.push_str(&format!("<{name}>"));
        }
        return Some(consumed);
    }
    if name == "a" || name == "mention" {
        if closing {
            if let Some((url, start)) = open_links.pop() {
                close_html_link(out, &url, start, links);
            }
            return Some(consumed);
        }
        let url = attr_value(attrs, if name == "a" { "href" } else { "url" })
            .or_else(|| attr_value(attrs, "href"))
            .or_else(|| attr_value(attrs, "url"))
            .unwrap_or_default();
        if vetted_dest(&url).is_some() {
            out.push('[');
            open_links.push((url, out.len()));
        } else {
            // Disallowed scheme: the element's text stays, unlinked.
            open_links.push((String::new(), out.len()));
        }
        let self_closing = attrs.trim_end().ends_with('/');
        if self_closing && let Some((url, start)) = open_links.pop() {
            close_html_link(out, &url, start, links);
        }
        return Some(consumed);
    }
    // Any other tag: dropped, its text kept.
    Some(consumed)
}

fn close_html_link(out: &mut String, url: &str, start: usize, links: &mut Links) {
    if url.is_empty() {
        return;
    }
    let text = out[start..].to_string();
    let Some(dest) = vetted_dest(url) else {
        return;
    };
    out.truncate(start);
    out.push_str(&if text.trim().is_empty() { dest.clone() } else { safe_label(&text) });
    out.push_str("](");
    out.push_str(&dest);
    out.push(')');
    links.push(if text.trim().is_empty() { url } else { &text }, url);
}

fn attr_value(attrs: &str, name: &str) -> Option<String> {
    let lower = attrs.to_ascii_lowercase();
    let mut from = 0;
    while let Some(pos) = lower[from..].find(name) {
        let at = from + pos;
        from = at + name.len();
        let before_ok = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let after = lower[from..].trim_start();
        if !before_ok || !after.starts_with('=') {
            continue;
        }
        let value_start = attrs.len() - after.len() + 1;
        let value = attrs[value_start..].trim_start();
        let parsed = match value.chars().next() {
            Some(q @ ('"' | '\'')) => value[1..].split(q).next().unwrap_or("").to_string(),
            // Unquoted: up to whitespace. `/` stays, so `url=https://x` survives;
            // a self-closing `href=x/>` keeps its slash, which is harmless.
            _ => value.split(char::is_whitespace).next().unwrap_or("").to_string(),
        };
        return Some(decode_entities(&parsed));
    }
    None
}

/// `[text](dest "title")` or `![alt](dest)`. Returns bytes consumed.
fn handle_md_link(rest: &str, out: &mut String, links: &mut Links) -> Option<usize> {
    let image = rest.starts_with('!');
    let open = usize::from(image);
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut close = None;
    let mut i = open;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 1,
            b'[' => depth += 1,
            b']' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            b'\n' if bytes.get(i + 1) == Some(&b'\n') => return None,
            _ => {}
        }
        i += 1;
    }
    let close = close?;
    if bytes.get(close + 1) != Some(&b'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut end = None;
    for (i, b) in bytes.iter().enumerate().skip(close + 1) {
        match b {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    end = Some(i);
                    break;
                }
            }
            b'\n' => return None,
            _ => {}
        }
    }
    let end = end?;
    let label = &rest[open + 1..close];
    let target = rest[close + 2..end].trim();
    let dest = target.split_whitespace().next().unwrap_or("");
    let dest = dest.trim_start_matches('<').trim_end_matches('>');
    let mut inner = String::new();
    let mut inner_links = Links::default();
    sanitize_text(label, &mut inner, &mut inner_links);
    for link in inner_links.0 {
        links.push(&link.text, &link.url);
    }
    if let Some(safe) = vetted_dest(dest) {
        // Only the vetted destination is emitted; any title is dropped.
        links.push(&inner, dest);
        out.push('[');
        out.push_str(&if inner.trim().is_empty() { safe.clone() } else { safe_label(&inner) });
        out.push_str("](");
        out.push_str(&safe);
        out.push(')');
    } else {
        out.push_str(&inner);
    }
    Some(end + 1)
}

// ── Plain text and sizes ────────────────────────────────────────────────────

/// Markdown and inline HTML to one line of plain text.
pub fn plain_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let t = text.trim();
    let t = t.trim_start_matches('#').trim_start();
    let t = t.trim_start_matches('>').trim_start();
    let t = list_item(t).map_or(t, |(_, rest)| rest);
    let t = t.strip_prefix("[ ] ").or_else(|| t.strip_prefix("[x] ")).unwrap_or(t);
    let bytes = t.as_bytes();
    let mut i = 0;
    while i < t.len() {
        let rest = &t[i..];
        match bytes[i] {
            b'<' => {
                if let Some(close) = rest.find('>') {
                    let inner = &rest[1..close];
                    if inner.to_ascii_lowercase().starts_with("br") {
                        out.push(' ');
                        i += close + 1;
                        continue;
                    }
                    let looks_tag = inner.starts_with('/') || inner.starts_with('!') || inner.chars().next().is_some_and(|c| c.is_ascii_alphabetic());
                    if looks_tag && !inner.contains("://") && !inner.starts_with("mast-artifact:") {
                        i += close + 1;
                        continue;
                    }
                    if looks_tag {
                        out.push_str(inner);
                        i += close + 1;
                        continue;
                    }
                }
                out.push('<');
                i += 1;
            }
            b'!' if rest.starts_with("![") => i += 1,
            b'[' => {
                if let Some(close) = rest.find("](")
                    && let Some(end) = rest[close..].find(')')
                {
                    out.push_str(&plain_text_inline(&rest[1..close]));
                    i += close + end + 1;
                    continue;
                }
                out.push('[');
                i += 1;
            }
            b'*' | b'`' => i += 1,
            b'_' if rest.starts_with("__") => i += 2,
            // `_emphasis_` delimiters, not snake_case: an underscore at a word edge.
            b'_' if !(i > 0 && bytes[i - 1].is_ascii_alphanumeric()) || !bytes.get(i + 1).is_some_and(u8::is_ascii_alphanumeric) => i += 1,
            _ => {
                let ch = rest.chars().next().unwrap_or(' ');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    decode_entities(&out).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn plain_text_inline(text: &str) -> String {
    text.replace(['*', '`'], "")
}

fn decode_entities(text: &str) -> String {
    if !text.contains('&') {
        return text.to_string();
    }
    text.replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// At most `max` characters, with an ellipsis when cut.
pub fn cap_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out = out.trim_end().to_string();
    out.push('…');
    out
}

/// Cut `text` to at most `max_bytes` on a block boundary (blank line outside
/// a fence), appending [`TRUNCATION_MARKER`]. A first block larger than the
/// cap is cut on a line, then a character boundary; a cut fence is closed.
pub fn truncate_blocks(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_string(), false);
    }
    let marker = format!("\n\n{TRUNCATION_MARKER}");
    let budget = max_bytes.saturating_sub(marker.len() + 5);
    let mut blocks: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut fence: Option<String> = None;
    let mut offset = 0;
    let mut prev_blank = false;
    for line in text.split_inclusive('\n') {
        let blank = line.trim().is_empty();
        fence = step_fence(fence, line);
        let in_fence = fence.is_some();
        if blank && !in_fence && !prev_blank && offset > start {
            blocks.push(&text[start..offset]);
            start = offset;
        }
        prev_blank = blank && !in_fence;
        offset += line.len();
    }
    if start < text.len() {
        blocks.push(&text[start..]);
    }
    let mut out = String::new();
    for block in &blocks {
        if out.len() + block.len() > budget {
            break;
        }
        out.push_str(block);
    }
    if out.trim().is_empty() {
        // The first block alone is too large: cut on a line boundary.
        let first = blocks.first().copied().unwrap_or(text);
        for line in first.split_inclusive('\n') {
            if out.len() + line.len() > budget {
                break;
            }
            out.push_str(line);
        }
        if out.trim().is_empty() {
            let mut end = budget.min(first.len());
            while !first.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&first[..end]);
        }
    }
    // A cut inside a fence is closed with the fence it opened with, dropping
    // trailing lines until the close and the marker fit.
    loop {
        let open = out.split_inclusive('\n').fold(None, step_fence);
        let Some(run) = open else { break };
        let close_len = run.len() + 1;
        if out.trim_end().len() + close_len + marker.len() <= max_bytes || !out.trim_end().contains('\n') {
            out = out.trim_end().to_string();
            out.push('\n');
            out.push_str(&run);
            break;
        }
        let keep = out.trim_end().rfind('\n').unwrap_or(0);
        out.truncate(keep);
    }
    let mut out = out.trim_end().to_string();
    out.push_str(&marker);
    (out, true)
}

/// Apply the 64 KB edition cap (D6): drop the bodies of the oldest
/// non-headline sections first (their headlines stay), then the headline's
/// body as a last resort. Returns how many bodies were dropped.
pub fn enforce_edition_cap(edition: &mut BriefingEdition) -> usize {
    let size = |e: &BriefingEdition| serde_json::to_vec(e).map_or(usize::MAX, |v| v.len());
    if size(edition) <= limits::MAX_EDITION_BYTES {
        return 0;
    }
    let headline = edition.headline.clone();
    let mut order: Vec<usize> = (0..edition.sections.len())
        .filter(|&i| edition.sections[i].digest.as_ref().is_some_and(|d| d.body.is_some()))
        .collect();
    order.sort_by_key(|&i| {
        let section = &edition.sections[i];
        (headline.as_ref() == Some(&section.task), section.run_at.unwrap_or(i64::MIN), i)
    });
    let mut dropped = 0;
    for i in order {
        if size(edition) <= limits::MAX_EDITION_BYTES {
            break;
        }
        if let Some(digest) = edition.sections[i].digest.as_mut() {
            digest.body = None;
            digest.body_truncated = true;
            dropped += 1;
        }
    }
    dropped
}

#[cfg(test)]
#[path = "briefing_feed_tests.rs"]
mod tests;
