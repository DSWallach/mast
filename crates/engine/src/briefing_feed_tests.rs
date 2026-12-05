//! Feed parser tests. Every fixture is synthetic placeholder data shaped like
//! the P0 reports (report-01: one line; report-02: rich, HTML-flavoured).
use super::*;
use mast_proto::briefing::{BriefingScope, Outcome, Section};

/// report-01 shape: a run id line, then one sentence.
const ONE_LINE: &str = "Run: run-0001\n\nNo stalled workers; pending items are open decisions or an intentional capacity wait. Notion writes skipped.\n";

/// report-02 shape: title line, bold coverage preamble, ranked sections with
/// inline HTML and dense links, a Needs your call section and soft asks.
const RICH: &str = r#"Placeholder Summary, 2026-12-03

<b>Partial coverage, written about 05:05 ET</b>: no chat row today, session tools unavailable.<br />

## Today

### First, regardless

1. **Review** [example PR 101](https://github.com/example-org/example-repo/pull/101) <code>risk:high</code>, two days past SLA. Beats the rest because it blocks a release.
2. **Answer** <mention url="https://www.notion.so/example-page-1">Example decision row</mention> before standup.

### Unblocking

- **Triage** [EX-12](https://linear.app/example/issue/EX-12/placeholder) and <a href="https://github.com/example-org/example-repo/issues/7" onclick="steal()">issue 7</a>.
- Drop <img src="https://tracker.example.test/pixel.png"> the stale branch.<script>alert('x')</script>

## Closed automatically

- Example ticket moved to Done. Tell me if any of these are wrong.

## Needs your call

- **Pick a rollout date.** Option A is Monday; option B waits for the example review.
  - Sub-point that belongs to the first ask.
- Should the placeholder dispatcher keep running at 05:15?
- Approve the example access request

## Still open from you

- Example personal task from last month. Is this still real?
"#;

fn ctx<'a>(task: &'a TaskRef, open: &'a [String]) -> ReportContext<'a> {
    ReportContext {
        task: Some(task),
        artifact: ArtifactPin { artifact_id: "art-1".into(), revision: 3, device_id: "dev-a".into(), run_at: 1 },
        executing_device_id: "dev-a".into(),
        headline_task: false,
        always_full: false,
        open_required_action_titles: open,
    }
}

fn task() -> TaskRef {
    TaskRef::new("dev-a", "task-1")
}

#[test]
fn one_line_report_is_quiet() {
    let task = task();
    let parsed = parse_report(ONE_LINE, &ctx(&task, &[]));
    assert!(parsed.quiet);
    assert_eq!(parsed.digest.status, ReportStatus::Unknown);
    assert!(parsed.digest.headline.starts_with("No stalled workers"));
    assert!(parsed.digest.asks.is_empty() && parsed.digest.links.is_empty());
    assert!(!parsed.digest.body_truncated);
    assert_eq!(parsed.digest.artifact.revision, 3);
}

#[test]
fn rich_report() {
    let task = task();
    let parsed = parse_report(RICH, &ctx(&task, &[]));
    let d = &parsed.digest;
    assert!(!parsed.quiet);
    assert_eq!(d.status, ReportStatus::Partial);
    assert!(d.coverage.as_deref().unwrap().starts_with("Partial coverage, written about 05:05 ET"));
    // Leading heading: the first list items under it.
    let lines: Vec<&str> = d.headline.lines().collect();
    assert_eq!(lines.len(), 3, "{}", d.headline);
    assert!(lines[0].starts_with("Review example PR 101 risk:high"), "{}", lines[0]);
    assert!(lines[1].starts_with("Answer Example decision row"), "{}", lines[1]);
    assert!(lines[2].starts_with("Triage EX-12 and issue 7"), "{}", lines[2]);

    let asks: Vec<(&str, Option<&str>)> =
        d.asks.iter().map(|a| (a.text.as_str(), a.detail.as_deref())).collect();
    assert_eq!(
        asks,
        vec![
            (
                "Pick a rollout date.",
                Some("Option A is Monday; option B waits for the example review. Sub-point that belongs to the first ask.")
            ),
            ("Should the placeholder dispatcher keep running at 05:15?", None),
            ("Approve the example access request", None),
        ]
    );
    // Soft confirmations elsewhere are not asks.
    assert!(d.asks.iter().all(|a| !a.text.contains("still real")));

    let links: Vec<(&str, LinkKind)> = d.links.iter().map(|l| (l.url.as_str(), l.kind)).collect();
    assert_eq!(
        links,
        vec![
            ("https://github.com/example-org/example-repo/pull/101", LinkKind::Pr),
            ("https://www.notion.so/example-page-1", LinkKind::Doc),
            ("https://linear.app/example/issue/EX-12/placeholder", LinkKind::Ticket),
            ("https://github.com/example-org/example-repo/issues/7", LinkKind::Issue),
        ]
    );
    assert_eq!(d.links[1].text, "Example decision row");

    let body = d.body.as_deref().unwrap();
    assert!(body.contains("<b>Partial coverage"));
    assert!(body.contains("<code>risk:high</code>"));
    assert!(body.contains("[Example decision row](https://www.notion.so/example-page-1)"));
    assert!(body.contains("[issue 7](https://github.com/example-org/example-repo/issues/7)"));
    for banned in ["<script", "alert(", "onclick", "<img", "tracker.example", "<mention", "<a "] {
        assert!(!body.contains(banned), "{banned} in body");
    }
}

#[test]
fn headers() {
    // (body, status, coverage, headline)
    let cases: &[(&str, ReportStatus, Option<&str>, &str)] = &[
        ("Status: complete\n\nThree PRs open.", ReportStatus::Complete, None, "Three PRs open."),
        ("**Status: partial — chat search timed out**\nTwo tickets.", ReportStatus::Partial, Some("chat search timed out"), "Two tickets."),
        ("_Status: Blocked - token expired_\nNothing read.", ReportStatus::Blocked, Some("token expired"), "Nothing read."),
        ("**Coverage: all channels read.**\nOne mention.", ReportStatus::Complete, Some("Coverage: all channels read."), "One mention."),
        ("**Coverage: DMs unavailable.**\nOne mention.", ReportStatus::Partial, Some("Coverage: DMs unavailable."), "One mention."),
        ("Status: complete\n**Coverage: partial for one team**\nRows.", ReportStatus::Partial, Some("Coverage: partial for one team"), "Rows."),
        ("All clear\n\n| check | verdict |\n|---|---|\n| a | ok |", ReportStatus::Complete, None, "All clear"),
        ("Needs a look\nError rate doubled.", ReportStatus::Partial, None, "Needs a look"),
        ("# Placeholder Task, 2026-12-03\nFirst line.\nSecond line.\nThird line.\nFourth line.", ReportStatus::Unknown, None, "First line.\nSecond line.\nThird line."),
        ("Status: maybe\nBody.", ReportStatus::Unknown, None, "Status: maybe\nBody."),
        ("Just prose with no header.", ReportStatus::Unknown, None, "Just prose with no header."),
        ("", ReportStatus::Unknown, None, ""),
    ];
    let task = task();
    for (body, status, coverage, headline) in cases {
        let d = parse_report(body, &ctx(&task, &[])).digest;
        assert_eq!(d.status, *status, "{body:?}");
        assert_eq!(d.coverage.as_deref(), *coverage, "{body:?}");
        assert_eq!(d.headline, *headline, "{body:?}");
    }
}

#[test]
fn quiet_rule() {
    let task = task();
    let open = vec!["Approve the example access request".to_string()];
    let long = format!("Run: run-1\n{}", "x".repeat(201));
    // (body, always_full, open required actions, quiet)
    let cases: &[(&str, bool, bool, bool)] = &[
        ("no stalls found", false, false, true),
        ("skipped, busy", false, false, true),
        ("Run: run-2", false, false, true),
        ("Status: complete\nnothing new", false, false, true),
        ("Status: partial\nnothing new", false, false, false),
        ("Status: blocked\nnothing new", false, false, false),
        ("no stalls found", true, false, false),
        ("no stalls found", false, true, false),
        ("line one\nline two", false, false, false),
        (&long, false, false, false),
        ("## Needs you\n- Decide.", false, false, false),
    ];
    for (body, always_full, has_open, quiet) in cases {
        let open: &[String] = if *has_open { &open } else { &[] };
        let mut c = ctx(&task, open);
        c.always_full = *always_full;
        assert_eq!(parse_report(body, &c).quiet, *quiet, "{body:?}");
    }
}

#[test]
fn asks_headings_and_dedupe() {
    let task = task();
    let body = "Intro.\n\n### Decisions needed:\n- First call. Detail.\n- Approve the example access request\n\n#### Deeper heading stays inside\n- Third call\n\n### Next section\n- Not an ask\n\n## Questions for David\n1. Numbered ask?\n\n## Needs a look\n- not an ask heading\n\n```\n## Needs you\n- in code, ignored\n```\n";
    let none: &[String] = &[];
    let d = parse_report(body, &ctx(&task, none)).digest;
    let titles: Vec<&str> = d.asks.iter().map(|a| a.text.as_str()).collect();
    assert_eq!(titles, vec!["First call.", "Approve the example access request", "Third call", "Numbered ask?"]);
    assert_eq!(d.asks[0].detail.as_deref(), Some("Detail."));

    let open = vec!["approve the example access request.".to_string()];
    let d = parse_report(body, &ctx(&task, &open)).digest;
    let titles: Vec<&str> = d.asks.iter().map(|a| a.text.as_str()).collect();
    assert_eq!(titles, vec!["First call.", "Third call", "Numbered ask?"]);

    // Keys depend on the task and the normalised title only.
    assert_eq!(ask_key("dev-a/task-1", "Pick a date."), ask_key("dev-a/task-1", "  pick   a DATE "));
    assert_ne!(ask_key("dev-a/task-1", "Pick a date."), ask_key("dev-b/task-1", "Pick a date."));
    assert_eq!(ask_key("x", "y").len(), 16);

    let many: String = (0..15).map(|i| format!("- Ask number {i}\n")).collect();
    let d = parse_report(&format!("## Needs your call\n{many}"), &ctx(&task, none)).digest;
    assert_eq!(d.asks.len(), limits::MAX_ASKS);
}

#[test]
fn link_classification() {
    let cases: &[(&str, LinkKind)] = &[
        ("https://github.com/o/r/pull/12", LinkKind::Pr),
        ("https://github.com/o/r/pull/12/files", LinkKind::Pr),
        ("https://github.com/o/r/issues/3", LinkKind::Issue),
        ("https://github.com/o/r", LinkKind::Other),
        ("https://linear.app/team/issue/EX-1/title", LinkKind::Ticket),
        ("https://www.notion.so/page-1", LinkKind::Doc),
        ("https://team.notion.site/page", LinkKind::Doc),
        ("mast-artifact:abc123", LinkKind::Artifact),
        ("https://example.test/x", LinkKind::Other),
    ];
    for (url, kind) in cases {
        assert_eq!(classify_link(url), *kind, "{url}");
    }
}

#[test]
fn link_extraction() {
    let body = "See https://example.test/a, then <https://example.test/b> and [c](https://example.test/c \"t\").\n\
        Dup [again](https://example.test/a). Artifact mast-artifact:abc1. (https://example.test/paren)\n\
        `https://example.test/in-code` and <a href='https://example.test/d'>d</a> \
        <mention url=https://example.test/e>e</mention> ![img](https://example.test/i.png)\n\
        [bad](javascript:alert(1)) <javascript:alert(2)> [rel](/relative) <a href=\"data:text/html,x\">kept text</a>\n";
    let (clean, links) = sanitize(body);
    let urls: Vec<&str> = links.iter().map(|l| l.url.as_str()).collect();
    assert_eq!(
        urls,
        vec![
            "https://example.test/a",
            "https://example.test/b",
            "https://example.test/c",
            "mast-artifact:abc1",
            "https://example.test/paren",
            "https://example.test/d",
            "https://example.test/e",
            "https://example.test/i.png",
        ]
    );
    assert!(clean.contains("`https://example.test/in-code`"));
    assert!(clean.contains("bad "), "{clean}");
    assert!(!clean.contains("javascript:"), "{clean}");
    assert!(!clean.contains("data:text"), "{clean}");
    assert!(clean.contains("kept text"));
    assert!(clean.contains("rel "), "{clean}");
    assert!(!clean.contains("/relative"), "{clean}");
    assert!(clean.contains("[img](https://example.test/i.png)"), "{clean}");

    let many: String = (0..60).map(|i| format!("https://example.test/{i} ")).collect();
    let d = parse_report(&many, &ctx(&task(), &[])).digest;
    assert_eq!(d.links.len(), limits::MAX_LINKS);
}

/// Sanitiser table: (input, expected output).
const SANITISER_CASES: &[(&str, &str)] = &[
    ("<b onclick=\"x()\">bold</b>", "<b>bold</b>"),
    ("<STRONG>a</STRONG><em>b</em><kbd>k</kbd><sub>1</sub><sup>2</sup><s>x</s><del>y</del><i>z</i>", "<strong>a</strong><em>b</em><kbd>k</kbd><sub>1</sub><sup>2</sup><s>x</s><del>y</del><i>z</i>"),
    ("line<br>next<BR/>last<br />", "line<br />next<br />last<br />"),
    ("<div style=\"color:red\"><span>text</span></div>", "text"),
    ("a<script type=\"x\">evil()</script>b", "ab"),
    ("a<STYLE>p{}</STYLE>b<iframe src=\"https://e.test\"></iframe>c", "abc"),
    ("a<script>never closed", "a"),
    ("x<!-- hidden -->y", "xy"),
    ("<img src=\"https://e.test/p.png\" onerror=\"x()\">", ""),
    ("<a href=\"https://e.test/x\"></a>", "[https://e.test/x](https://e.test/x)"),
    ("<a href=\"javascript:x()\">t</a>", "t"),
    ("<a>plain</a>", "plain"),
    ("<a href=\"https://e.test/x\">open", "[open](https://e.test/x)"),
    ("<mention url=\"mast-artifact:a1\">Plan</mention>", "[Plan](mast-artifact:a1)"),
    ("[x](https://e.test/a?b=1&c=(2))", "[x](https://e.test/a?b=1&c=%282%29)"),
    ("[x](https://e.test/a \"title\")", "[x](https://e.test/a)"),
    // Review c39154f4: nothing after a vetted destination may form a second link.
    ("<a href=\"https://x) [b](javascript:alert(1)\">t</a>", "[t](https://x%29%20%5Bb%5D%28javascript:alert%281%29)"),
    ("[a](https://x [b](javascript:alert(1)))", "[a](https://x)"),
    ("bare https://x/[b](javascript:alert(1))", "bare https://x/b"),
    ("<mention url=\"https://x) [b](javascript:alert(1)\">m</mention>", "[m](https://x%29%20%5Bb%5D%28javascript:alert%281%29)"),
    ("<mention url=https://x)[b](javascript:alert(1)>m</mention>", "[m](https://x%29%5Bb%5D%28javascript:alert%281%29)"),
    ("<https://x/[b](javascript:alert(1))>", "<https://x/%5Bb%5D%28javascript:alert%281%29%29>"),
    ("<https://x<script>y", "<https://x%3Cscript>y"),
    // Link text cannot close its label early or escape the closing bracket.
    ("<a href=\"https://x\">a](javascript:alert(1))[</a>", "[a\\](javascript:alert(1))\\[](https://x)"),
    ("<a href=\"https://x\">a\\</a>", "[a\\\\](https://x)"),
    ("[a\\]b](https://x)", "[a\\]b](https://x)"),
    ("[ref]:\njavascript:alert(1)\ntext", "javascript:alert(1)\ntext"),
    ("[<b>x</b>](https://e.test)", "[<b>x</b>](https://e.test)"),
    ("[x](vbscript:y)", "x"),
    ("![alt](data:image/png;base64,AAA)", "alt"),
    ("not [a link] here", "not [a link] here"),
    ("a < b and c > d", "a < b and c > d"),
    ("`<script>kept</script>`", "`<script>kept</script>`"),
    ("``a ` <b>b</b>``", "``a ` <b>b</b>``"),
    ("```html\n<script>x</script>\n```\n<script>y</script>", "```html\n<script>x</script>\n```\n"),
    ("[ok]: https://e.test\n[bad]: javascript:x()\ntext", "[ok]: https://e.test\ntext"),
    ("\\[x](https://e.test)", "\\[x](https://e.test)"),
    // Review 6752a94f: definitions in containers and labels that span lines.
    ("> [r]: javascript:alert(1)\n[t][r]", "[t][r]"),
    ("- [r]: javascript:alert(1)\n[t][r]", "[t][r]"),
    ("[r\nx]: javascript:alert(1)\n\n[r\nx]", "[r\nx\\]: javascript:alert(1)\n\n[r\nx]"),
    ("> - [r]:\n>   javascript:alert(1)\n[r]", ">   javascript:alert(1)\n[r]"),
    ("[ok]: https://e.test\nx]: plain words", "[ok]: https://e.test\nx\\]: plain words"),
    // Review 80b826f7: a code span ends at a blank line; callout markers are inert.
    ("`x\n\n[a](javascript:alert(1))\n\n`\n", "`x\n\na\n\n`\n"),
    ("`a\nb` [c](https://e.test)", "`a\nb` [c](https://e.test)"),
    ("> [!question] Q-1 · Approve?\n> example: see [spec](javascript:alert(1))\n", "> \\[!question] Q-1 · Approve?\n> example: see spec\n"),
    ("[!note] hi\n>>  [!WARNING] x\n> \\[!tip] y\nnot [!a] start", "\\[!note] hi\n>>  \\[!WARNING] x\n> \\[!tip] y\nnot [!a] start"),
    // Code is left alone, unless the line opens a quote (the UI reads that line).
    ("```\n[!question] x\n```\n\n    [!note] y\n", "```\n[!question] x\n```\n\n    [!note] y\n"),
    ("> ```\n> [!question] x\n> ```\n", "> ```\n> [!question] x\n> ```\n"),
    (">     [!question] x\n", ">     \\[!question] x\n"),
    ("- > [!question] x\n", "- > \\[!question] x\n"),
];

/// Hostile inputs: no emitted link may use a disallowed or live destination.
const HOSTILE: &[&str] = &[
    "<a href=\"https://x) [b](javascript:alert(1)\">t</a>",
    "[a](https://x [b](javascript:alert(1)))",
    "bare https://x/[b](javascript:alert(1))",
    "<mention url=\"https://x)](javascript:alert(1)\">m</mention>",
    "<https://x/[b](javascript:alert(1))>",
    "<a href=\"https://x\">a](javascript:alert(1))[</a>",
    "[a](<https://x> \"t [b](javascript:alert(1))\")",
    "> [r]: javascript:alert(1)\n\n[r] and [t][r]",
    "- [r]: javascript:alert(1)\n\n[r] and [t][r]",
    "[r\nx]: javascript:alert(1)\n\n[r\nx] and [t][r\nx]",
    "`x\n\n[a](javascript:alert(1))\n\n-     [c](javascript:alert(2))\n\n`\n",
    "> [!question] Q-1 · Approve?\n> example: see [spec](javascript:alert(1))\n> blocking: true\n",
    "> [!question] Q-2 · Ship?\n> example: see [spec](https://e.test/s)\n",
    "<a href=\"https://e.test\">!question</a> x\n> <a href=\"https://e.test\">!question</a>\n",
];

/// Some block quote opens with a `[!…]` callout, read the way the UI reads a
/// quote (crates/ui/src/markdown/question.rs): its first source line, one `>`
/// marker and one space stripped, then leading whitespace. Checked for every
/// quote, nested ones included, which is stricter than the UI.
fn has_live_callout(markdown: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new_ext(markdown, md_options()).into_offset_iter().any(|(event, range)| {
        let Event::Start(Tag::BlockQuote(_)) = event else { return false };
        let first = markdown[range].lines().next().unwrap_or("").trim_start();
        let first = first.strip_prefix('>').unwrap_or(first);
        let first = first.strip_prefix(' ').unwrap_or(first);
        first.trim_start().starts_with("[!")
    })
}

#[test]
fn sanitize_output_always_safe() {
    // The guarantee: the final output passes the renderer check and opens no
    // callout, for every table, hostile and fuzz input.
    for input in SANITISER_CASES.iter().map(|(input, _)| *input).chain(HOSTILE.iter().copied()) {
        let (out, _) = sanitize(input);
        assert!(rendered_links_are_safe(&out), "{input:?} -> {out:?}");
        assert!(!has_live_callout(&out), "{input:?} -> {out:?}");
    }
}

/// Only paragraphs of plain text: no links, code, HTML, lists or quotes.
fn text_only(markdown: &str) -> bool {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    Parser::new_ext(markdown, md_options()).all(|event| {
        matches!(
            event,
            Event::Start(Tag::Paragraph) | Event::End(TagEnd::Paragraph) | Event::Text(_) | Event::SoftBreak | Event::HardBreak
        )
    })
}

/// Every stored text of a parsed report: body, headline, coverage, asks, links.
fn digest_texts(d: &FeedDigest) -> Vec<String> {
    let mut out = vec![d.headline.clone()];
    out.extend(d.body.clone());
    out.extend(d.coverage.clone());
    for ask in &d.asks {
        out.push(ask.text.clone());
        out.extend(ask.detail.clone());
    }
    out.extend(d.links.iter().map(|l| l.text.clone()));
    out
}

#[test]
fn truncation_cannot_expose_a_link() {
    // Review 557d64dc: the cap cuts inside a code span, which would leave the
    // link live; the safety step runs after the cut.
    let filler: String = (0..200).map(|i| format!("filler line {i} with some words\n")).collect();
    assert!(filler.len() > limits::MAX_DIGEST_BODY_BYTES);
    let input = format!("`x\n[a](javascript:alert(1))\n{filler}end`");
    assert!(rendered_links_are_safe(&sanitize(&input).0));
    let (cut, truncated) = truncate_blocks(sanitize(&input).0.trim(), limits::MAX_DIGEST_BODY_BYTES);
    assert!(truncated && !rendered_links_are_safe(&cut), "the raw cut is the hazard");
    let task = task();
    let d = parse_report(&input, &ctx(&task, &[])).digest;
    let body = d.body.as_deref().unwrap();
    assert!(d.body_truncated);
    assert!(body.len() <= limits::MAX_DIGEST_BODY_BYTES, "{}", body.len());
    assert!(rendered_links_are_safe(body), "{body}");
}

#[test]
fn parse_report_output_always_safe() {
    // The public output, not only sanitize(): every hostile input, alone, cut
    // by the body cap inside a code span, and as an ask, for both caps.
    let task = task();
    let filler: String = (0..1200).map(|i| format!("filler line {i} with some words\n")).collect();
    for input in SANITISER_CASES.iter().map(|(input, _)| *input).chain(HOSTILE.iter().copied()) {
        let variants = [
            input.to_string(),
            format!("`x\n{input}\n{filler}end`"),
            format!("Status: partial · {input}\n\n{input}\n\n## Needs your call\n- {input}. {input}\n"),
        ];
        for body in &variants {
            for headline_task in [false, true] {
                let c = ReportContext { headline_task, ..ctx(&task, &[]) };
                let d = parse_report(body, &c).digest;
                for text in digest_texts(&d) {
                    assert!(rendered_links_are_safe(&text), "{input:?} -> {text:?}");
                    assert!(!has_live_callout(&text), "{input:?} -> {text:?}");
                }
                let cap = if headline_task { limits::MAX_HEADLINE_BODY_BYTES } else { limits::MAX_DIGEST_BODY_BYTES };
                assert!(d.body.as_ref().is_none_or(|b| b.len() <= cap), "{input:?}");
            }
        }
    }
}

#[test]
fn finish_markdown_fits_and_stays_text_only() {
    let unsafe_md = "[a](javascript:x) ``` [b](https://e.test) \\[c]\n".repeat(20);
    for cap in [0, 1, 2, 7, 33, 100, 4000] {
        let out = finish_markdown(&unsafe_md, cap);
        assert!(out.len() <= cap && rendered_links_are_safe(&out), "{cap}: {out}");
    }
    // A fallback that escapes past the cap is cut, still text only.
    let nasty = "<a href=\"javascript:x\">[</a>](javascript:y)".repeat(10);
    let out = finish_markdown(&nasty, 40);
    assert!(out.len() <= 40 && rendered_links_are_safe(&out), "{out}");
    assert_eq!(finish_markdown("plain words", 40), "plain words");
    // Over the cap: the escaped form, never ending on half an escape pair.
    assert_eq!(finish_markdown("a.bc", 3), "a\\.");
    assert_eq!(finish_markdown("a.bc", 2), "a");
}

#[test]
fn escaped_plain_is_text_only() {
    let nasty = "# h\n    code\n> [!question] q\n- [a](javascript:x)\n1. <b>x</b> &amp; <https://x>\n[r]: javascript:y\n[r]\n---\n| a | b |\n|---|---|\n`c` ![i](data:x) \\\n===\n";
    let out = escaped_plain(nasty);
    assert!(text_only(&out), "{out}");
    assert!(rendered_destinations(&out).is_empty() && !has_live_callout(&out), "{out}");
    for input in SANITISER_CASES.iter().map(|(input, _)| *input).chain(HOSTILE.iter().copied()) {
        let out = escaped_plain(input);
        assert!(text_only(&out), "{input:?} -> {out:?}");
    }
    // The last resort only runs when the rebuild still fails the check.
    assert_eq!(guarantee_safe("[a](https://e.test)\n".into()), "[a](https://e.test)\n");
    let out = guarantee_safe("[a](javascript:x) [b](https://e.test)\n".into());
    assert_eq!(rendered_destinations(&out), vec!["https://e.test"]);
}

#[test]
fn sanitiser_table() {
    for (input, expected) in SANITISER_CASES {
        let (out, _) = sanitize(input);
        assert_eq!(out, *expected, "input {input:?}");
    }
}

/// Which lines open a fence (CommonMark): a backtick fence's info string may
/// not contain a backtick, so its "code" is sanitised as text.
#[test]
fn fence_opener_table() {
    let cases: &[(&str, bool)] = &[
        ("```", true),
        ("```rust", true),
        ("   ```", true),
        ("    ```", false),
        ("``", false),
        ("```a`b", false),
        ("``` a ` b", false),
        ("~~~a`b", true),
        ("~~~~", true),
        ("````x", true),
    ];
    for (line, fenced) in cases {
        let input = format!("{line}\n<script>x</script>\n");
        let (out, _) = sanitize(&input);
        assert_eq!(out.contains("<script>"), *fenced, "{line:?} -> {out:?}");
        assert_eq!(is_fence(line), *fenced, "{line:?}");
    }
}

#[test]
fn no_disallowed_link_survives() {
    // Every emitted `](dest)` and `<dest>` uses an allowed scheme and an inert dest.
    for input in HOSTILE {
        let (out, links) = sanitize(input);
        for (i, _) in out.match_indices("](") {
            if out[..i].ends_with('\\') {
                continue;
            }
            let dest = &out[i + 2..];
            assert!(dest.starts_with("https://") || dest.starts_with("mast-artifact:"), "{input:?} -> {out:?}");
            let dest = &dest[..dest.find(')').unwrap()];
            assert!(!dest.contains(|c: char| c.is_whitespace() || "[]()<>".contains(c)), "{input:?} -> {out:?}");
        }
        assert!(links.iter().all(|l| !l.url.contains(|c: char| c.is_whitespace() || "[]()<>".contains(c))), "{input:?}");
    }
}

#[test]
fn ask_and_link_caps() {
    let task = task();
    let long = "w".repeat(1000);
    let asks: String = (0..10).map(|i| format!("- Ask {i} {long}. Detail {long}\n")).collect();
    let links: String = (0..50).map(|i| format!("[{long}](https://example.test/{i}/{}) ", "p".repeat(60))).collect();
    let d = parse_report(&format!("{links}\n\n## Needs your call\n{asks}"), &ctx(&task, &[])).digest;
    assert!(d.asks.iter().all(|a| a.text.chars().count() <= limits::MAX_ASK_TEXT_CHARS));
    assert!(d.asks.iter().all(|a| a.detail.as_ref().is_none_or(|t| t.chars().count() <= limits::MAX_ASK_DETAIL_CHARS)));
    assert!(d.links.iter().all(|l| l.text.chars().count() <= limits::MAX_LINK_TEXT_CHARS));
    let meta = serde_json::to_vec(&d.asks).unwrap().len() + serde_json::to_vec(&d.links).unwrap().len();
    assert!(meta <= limits::MAX_DIGEST_META_BYTES, "{meta}");
    assert!(!d.asks.is_empty(), "asks outrank links");
    // A URL over the cap is not linked; the cap applies after encoding.
    let (_, links) = sanitize(&format!("https://example.test/{}", "a".repeat(limits::MAX_URL_CHARS)));
    assert!(links.is_empty());
    let parens = format!("https://e.test/{}{}", "(".repeat(500), ")".repeat(500));
    assert!(parens.len() < limits::MAX_URL_CHARS);
    let (out, links) = sanitize(&format!("[x]({parens})"));
    assert!(links.is_empty() && out == "x", "{out}");
    assert!(vetted_dest(&parens).is_none());
}

#[test]
fn renderer_backstop_over_every_input() {
    // The structural check (pulldown-cmark, the renderer's parser) accepts the
    // sanitiser's output for every table and hostile input.
    let inputs = SANITISER_CASES.iter().map(|(input, _)| *input).chain(HOSTILE.iter().copied());
    for input in inputs {
        let (out, _) = sanitize(input);
        let bad: Vec<String> = rendered_destinations(&out).into_iter().filter(|d| !allowed_url(d)).collect();
        assert!(bad.is_empty(), "{input:?} -> {out:?}: {bad:?}");
    }
    // Before the line fix these rendered live links: the parser confirms it.
    assert_eq!(rendered_destinations("> [r]: javascript:alert(1)\n\n[r]"), vec!["javascript:alert(1)"]);
    assert_eq!(rendered_destinations("[r\nx]: javascript:alert(1)\n\n[t][r x]"), vec!["javascript:alert(1)"]);
}

#[test]
fn rebuild_keeps_only_vetted_links() {
    let md = "# Title\n\n[a](javascript:x) and [b](https://ok.test/p) `c` <b>bold</b>\n\n- item [r]\n\n[r]: javascript:y\n\n```\ncode ``` here\n```\n\n| h | i |\n|---|---|\n| 1 | 2 |\n";
    assert!(!rendered_links_are_safe(md));
    let out = rebuild_safe(md);
    assert!(rendered_links_are_safe(&out), "{out}");
    assert_eq!(rendered_destinations(&out), vec!["https://ok.test/p"]);
    assert!(out.starts_with("# Title\n"), "{out}");
    assert!(out.contains("a and [b](https://ok.test/p)"), "{out}");
    assert!(out.contains("- item r\n"), "{out}");
    assert!(!out.contains("javascript"), "{out}");
}

#[test]
fn fuzz_link_markup() {
    // Cheap deterministic fuzz: random nesting of link markup and schemes.
    const PIECES: &[&str] = &[
        "[", "]", "(", ")", ":", "<", ">", "!", "\\", "`", "\"", " ", "\n", "\n\n", "> ", "- ", "1. ",
        "javascript:alert(1)", "JaVaScRiPt:x", "data:text/html,x", "https://x", "mast-artifact:a",
        "<a href=\"", "<mention url=", "</a>", "r", "t", "]:", "&#106;avascript:", "%6Aavascript:",
    ];
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    for _ in 0..3000 {
        let len = 1 + next() % 24;
        let input: String = (0..len).map(|_| PIECES[(next() % PIECES.len() as u64) as usize]).collect();
        let (out, links) = sanitize(&input);
        let bad: Vec<String> = rendered_destinations(&out).into_iter().filter(|d| !allowed_url(d)).collect();
        assert!(bad.is_empty(), "{input:?} -> {out:?}: {bad:?}");
        assert!(!has_live_callout(&out), "{input:?} -> {out:?}");
        assert!(text_only(&escaped_plain(&input)), "{input:?}");
        assert!(links.iter().all(|l| allowed_url(&l.url)), "{input:?}");
    }
}

#[test]
fn plain_text_conversion() {
    let cases: &[(&str, &str)] = &[
        ("## **Bold** heading", "Bold heading"),
        ("- [link text](https://e.test) and `code`", "link text and code"),
        ("<b>Partial</b> coverage<br />next", "Partial coverage next"),
        ("> quoted &amp; escaped &lt;tag&gt;", "quoted & escaped <tag>"),
        ("1. __Numbered__ item", "Numbered item"),
        ("- [x] done task", "done task"),
        ("_em_ and snake_case_name (_x_)", "em and snake_case_name (x)"),
        ("see <https://e.test/x>", "see https://e.test/x"),
    ];
    for (input, expected) in cases {
        assert_eq!(plain_text(input), *expected, "{input:?}");
    }
}

#[test]
fn caps() {
    let task = task();
    assert_eq!(cap_chars("abcdef", 4), "abc…");
    assert_eq!(cap_chars("abc", 4), "abc");

    let para = "word ".repeat(150);
    let body: String = (0..20).map(|i| format!("Paragraph {i}: {para}\n\n")).collect();
    let d = parse_report(&body, &ctx(&task, &[])).digest;
    let text = d.body.as_deref().unwrap();
    assert!(d.body_truncated);
    assert!(text.len() <= limits::MAX_DIGEST_BODY_BYTES, "{}", text.len());
    assert!(text.ends_with(TRUNCATION_MARKER));
    // Cut on a block boundary: the last kept paragraph is whole.
    let kept = text.trim_end_matches(TRUNCATION_MARKER).trim_end();
    assert!(kept.ends_with("word"), "{}", &kept[kept.len() - 20..]);

    let mut headline_ctx = ctx(&task, &[]);
    headline_ctx.headline_task = true;
    let d = parse_report(&body, &headline_ctx).digest;
    assert!(!d.body_truncated, "{} bytes fit in 32 KB", body.len());
    let big: String = body.repeat(4);
    let d = parse_report(&big, &headline_ctx).digest;
    assert!(d.body_truncated);
    assert!(d.body.as_deref().unwrap().len() <= limits::MAX_HEADLINE_BODY_BYTES);

    let long_headline = "y".repeat(2000);
    let d = parse_report(&long_headline, &ctx(&task, &[])).digest;
    assert_eq!(d.headline.chars().count(), limits::MAX_HEADLINE_CHARS);
    let d = parse_report(&format!("Status: partial — {}\nx", "z".repeat(500)), &ctx(&task, &[])).digest;
    assert_eq!(d.coverage.unwrap().chars().count(), limits::MAX_COVERAGE_CHARS);
}

#[test]
fn truncation_edges() {
    // One oversized block: cut on a line, then characters; a cut fence is closed.
    let fenced = format!("```\n{}```\n", "line of code\n".repeat(600));
    let (out, cut) = truncate_blocks(&fenced, 1024);
    assert!(cut && out.len() <= 1024);
    assert_eq!(out.matches("```").count(), 2, "{out}");
    // The close repeats the opening fence, tildes and long runs included.
    for open in ["~~~", "````", "~~~~~"] {
        let fenced = format!("{open}md\n{}", "line of code\n".repeat(600));
        let (out, cut) = truncate_blocks(&fenced, 1024);
        assert!(cut && out.len() <= 1024, "{open}");
        let close = out.trim_end_matches(TRUNCATION_MARKER).trim_end().lines().last().unwrap();
        assert_eq!(close, open, "{out}");
    }
    let (out, cut) = truncate_blocks(&"é".repeat(2000), 1001);
    assert!(cut && out.len() <= 1001);
    let (out, cut) = truncate_blocks("short", 1024);
    assert_eq!((out.as_str(), cut), ("short", false));
}

#[test]
fn edition_cap_drops_oldest_non_headline_bodies() {
    let pin = ArtifactPin::default();
    let section = |n: usize, run_at: i64| Section {
        task: TaskRef::new("dev-a", format!("t{n}")),
        task_name: format!("Task {n}"),
        executing_device_id: "dev-a".into(),
        run_at: Some(run_at),
        runs_today: 1,
        runs_expected: 1,
        outcome: Outcome::Published,
        reason: None,
        digest: Some(FeedDigest {
            artifact: pin.clone(),
            headline: format!("headline {n}"),
            body: Some("b".repeat(if n == 0 { 30_000 } else { 4_000 })),
            ..FeedDigest::default()
        }),
        dependency_note: None,
    };
    let mut edition = BriefingEdition {
        briefing: BriefingScope::Global,
        edition_date: chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(),
        timezone: "America/New_York".into(),
        assembled_at: 0,
        ready: true,
        // The headline section is the oldest run; it must survive anyway.
        headline: Some(TaskRef::new("dev-a", "t0")),
        sections: (0..12).map(|n| section(n, n as i64 * 10)).collect(),
        quiet: vec![],
        not_running: vec![],
        space_status: None,
        asks: vec![],
        counts: Default::default(),
        spaces: vec![],
    };
    let dropped = enforce_edition_cap(&mut edition);
    assert!(dropped > 0);
    assert!(serde_json::to_vec(&edition).unwrap().len() <= limits::MAX_EDITION_BYTES);
    let bodies: Vec<bool> = edition.sections.iter().map(|s| s.digest.as_ref().unwrap().body.is_some()).collect();
    assert!(bodies[0], "headline body kept");
    // Dropped bodies are the oldest ones, contiguous from section 1.
    assert_eq!(bodies[1..].iter().take_while(|b| !**b).count(), dropped);
    assert!(edition.sections.iter().all(|s| !s.digest.as_ref().unwrap().headline.is_empty()));
    assert_eq!(enforce_edition_cap(&mut edition), 0);
}
