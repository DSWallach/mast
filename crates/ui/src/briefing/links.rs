//! Link handling on the Briefing page (P3 mockup 4, variant B): every link
//! is checked again at click, after the engine vetted it at render. Trusted
//! hosts open directly, any other host confirms, and the lookalike, user
//! name, plain `http` and text-mismatch warnings always confirm, trusted or
//! not. Pure, so each row of the mockup's table is a test.

use mast_proto::briefing::limits::MAX_URL_CHARS;

/// Hosts that open with no prompt from day one.
pub(crate) const PRESET_TRUSTED_HOSTS: &[&str] = &["github.com", "linear.app", "notion.so", "app.slack.com"];

const ARTIFACT_SCHEME: &str = "mast-artifact:";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Warning {
    /// A punycode (`xn--`) host: it can mix scripts to imitate another.
    Lookalike { decoded: String, raw: String },
    /// `https://github.com@evil.test/`: the real host isn't the one it reads as.
    UserName { user: String },
    /// Plain `http`.
    NotEncrypted,
    /// The link text names a different host from the URL's.
    TextHost { text_host: String },
}

impl Warning {
    pub(crate) fn message(&self, host: &str) -> String {
        match self {
            Self::Lookalike { decoded, raw } => {
                format!("Lookalike: the host {decoded} is spelled {raw}. It can imitate a different site.")
            }
            Self::UserName { user } => {
                format!("The link starts with \u{201c}{user}@\u{201d}, but it goes to {host}.")
            }
            Self::NotEncrypted => "Not encrypted: this link uses http.".into(),
            Self::TextHost { text_host } => format!("The link text says {text_host}, but it goes to {host}."),
        }
    }

    /// Lookalike and user-name warnings are shown in red.
    pub(crate) fn severe(&self) -> bool {
        matches!(self, Self::Lookalike { .. } | Self::UserName { .. })
    }
}

/// The confirm dialog's content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Confirm {
    pub url: String,
    /// The real host (what the browser connects to), drawn in bold.
    pub host: String,
    /// The URL split around the host for display: `https://`, host, `/path…`.
    pub before_host: String,
    pub after_host: String,
    pub warnings: Vec<Warning>,
    /// "Don't ask again for this host" is offered only when nothing warns.
    pub can_trust: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LinkDecision {
    /// Nothing opens; the toast says why.
    Blocked { reason: String },
    /// A `mast-artifact:` link, opened in Mast.
    OpenInMast { url: String },
    /// A trusted host with no warnings.
    Open { url: String },
    Confirm(Confirm),
}

/// File extensions that read as a bare file name, not a host, when the link
/// text is just `name.ext` ("README.md", "view.rs", "Cargo.toml"). Several
/// are also country domains, so only bare text is read this way: with a
/// scheme or a path after it, the first part is still taken as a host.
const FILE_EXTENSIONS: &[&str] = &[
    "c", "cfg", "conf", "cpp", "cs", "css", "csv", "dart", "diff", "env", "ex", "exs", "gif", "go", "gz", "h", "hpp",
    "html", "ini", "ipynb", "java", "jpeg", "jpg", "js", "json", "jsx", "kt", "lock", "log", "lua", "md", "mjs", "mod",
    "nix", "patch", "pdf", "php", "pl", "png", "proto", "py", "rb", "rs", "scss", "sh", "sql", "sum", "svelte", "svg",
    "swift", "tar", "toml", "ts", "tsx", "txt", "vue", "xml", "yaml", "yml", "zip",
];

/// The host a link's text names, when the text reads as one
/// ("github.com/acme/api", "https://linear.app/x"). A bare file name
/// ("README.md", "view.rs") isn't a host.
fn text_host(text: &str) -> Option<String> {
    let text = text.trim();
    let (has_scheme, rest) = text.split_once("://").map_or((false, text), |(_, rest)| (true, rest));
    let first = rest.split(['?', '#', ' ']).next()?;
    let has_path = first.contains('/');
    let host = first.split('/').next()?.trim_end_matches('.').to_ascii_lowercase();
    let host = host.rsplit('@').next()?.split(':').next()?.to_owned();
    let labels: Vec<&str> = host.split('.').collect();
    let looks_like_host = labels.len() >= 2
        && labels.iter().all(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
        && labels.last().is_some_and(|tld| tld.len() >= 2 && tld.chars().all(|c| c.is_ascii_alphabetic()));
    let bare_file_name = !has_scheme
        && !has_path
        && labels.len() == 2
        && labels.last().is_some_and(|ext| FILE_EXTENSIONS.contains(ext));
    (looks_like_host && !bare_file_name).then_some(host)
}

fn same_site(host: &str, other: &str) -> bool {
    let strip = |h: &str| h.strip_prefix("www.").unwrap_or(h).to_owned();
    let (host, other) = (strip(host), strip(other));
    host == other || host.ends_with(&format!(".{other}"))
}

/// Whether `host` is trusted: a preset or user host, or a subdomain of one.
pub(crate) fn is_trusted(host: &str, trusted: &[String]) -> bool {
    let host = host.to_ascii_lowercase();
    PRESET_TRUSTED_HOSTS
        .iter()
        .map(|h| (*h).to_owned())
        .chain(trusted.iter().map(|h| h.trim().to_ascii_lowercase()))
        .filter(|h| !h.is_empty())
        .any(|h| host == h || host.ends_with(&format!(".{h}")))
}

/// Check a link at click. `text` is the link's visible text.
pub(crate) fn check(url: &str, text: &str, trusted: &[String]) -> LinkDecision {
    let url = url.trim();
    if url.chars().count() > MAX_URL_CHARS {
        return LinkDecision::Blocked { reason: "This link is too long to open safely.".into() };
    }
    if url.get(..ARTIFACT_SCHEME.len()).is_some_and(|s| s.eq_ignore_ascii_case(ARTIFACT_SCHEME)) {
        return if url.len() > ARTIFACT_SCHEME.len() {
            LinkDecision::OpenInMast { url: url.to_owned() }
        } else {
            LinkDecision::Blocked { reason: "This artifact link has no target.".into() }
        };
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return LinkDecision::Blocked { reason: "This link can't be read, so it wasn't opened.".into() };
    };
    let scheme = parsed.scheme();
    if scheme != "https" && scheme != "http" {
        return LinkDecision::Blocked { reason: format!("{scheme}: links aren't opened from a briefing.") };
    }
    let Some(host) = parsed.host_str().map(str::to_ascii_lowercase).filter(|h| !h.is_empty()) else {
        return LinkDecision::Blocked { reason: "This link has no host, so it wasn't opened.".into() };
    };

    let mut warnings = Vec::new();
    if host.split('.').any(|label| label.starts_with("xn--")) {
        let (decoded, _) = idna::domain_to_unicode(&host);
        warnings.push(Warning::Lookalike { decoded, raw: host.clone() });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        warnings.push(Warning::UserName { user: parsed.username().to_owned() });
    }
    if scheme == "http" {
        warnings.push(Warning::NotEncrypted);
    }
    if let Some(named) = text_host(text)
        && !same_site(&host, &named)
    {
        warnings.push(Warning::TextHost { text_host: named });
    }

    if warnings.is_empty() && is_trusted(&host, trusted) {
        return LinkDecision::Open { url: parsed.to_string() };
    }
    let shown = parsed.to_string();
    let (before_host, after_host) = match shown.find(&host) {
        // The host after "scheme://user@": split at its last occurrence in
        // the authority so the user name stays in the plain part.
        Some(_) => {
            let authority_end = shown[scheme.len() + 3..]
                .find(['/', '?', '#'])
                .map_or(shown.len(), |i| i + scheme.len() + 3);
            let start = shown[..authority_end].rfind(&host).unwrap_or(scheme.len() + 3);
            (shown[..start].to_owned(), shown[start + host.len()..].to_owned())
        }
        None => (format!("{scheme}://"), String::new()),
    };
    LinkDecision::Confirm(Confirm {
        url: shown,
        can_trust: warnings.is_empty(),
        host,
        before_host,
        after_host,
        warnings,
    })
}

/// Add `host` to the user's trusted list ("Don't ask again for this host").
/// Returns `false` when it was already there or is a preset.
pub(crate) fn trust(trusted: &mut Vec<String>, host: &str) -> bool {
    let host = host.trim().to_ascii_lowercase();
    if host.is_empty() || PRESET_TRUSTED_HOSTS.contains(&host.as_str()) || trusted.iter().any(|h| h.eq_ignore_ascii_case(&host)) {
        return false;
    }
    trusted.push(host);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none() -> Vec<String> {
        vec![]
    }

    fn confirm(url: &str, text: &str) -> Confirm {
        match check(url, text, &none()) {
            LinkDecision::Confirm(c) => c,
            other => panic!("expected a confirm for {url}, got {other:?}"),
        }
    }

    #[test]
    fn a_trusted_host_opens_directly() {
        assert_eq!(
            check("https://github.com/acme/api/pull/4182", "PR 4182", &none()),
            LinkDecision::Open { url: "https://github.com/acme/api/pull/4182".into() }
        );
        assert!(matches!(check("https://api.github.com/x", "x", &none()), LinkDecision::Open { .. }));
        assert!(matches!(check("https://linear.app/acme/issue/ENG-311", "ENG-311", &none()), LinkDecision::Open { .. }));
    }

    #[test]
    fn any_other_host_confirms_and_can_be_trusted() {
        let c = confirm("https://intranet.acme.test/status", "intranet status");
        assert_eq!(c.host, "intranet.acme.test");
        assert_eq!(c.before_host, "https://");
        assert_eq!(c.after_host, "/status");
        assert!(c.warnings.is_empty());
        assert!(c.can_trust);
        let mut trusted = none();
        assert!(trust(&mut trusted, "intranet.acme.test"));
        assert!(!trust(&mut trusted, "INTRANET.acme.test"));
        assert!(!trust(&mut trusted, "github.com"));
        assert!(matches!(check("https://intranet.acme.test/status", "intranet status", &trusted), LinkDecision::Open { .. }));
    }

    #[test]
    fn bad_schemes_and_long_urls_are_blocked() {
        for url in ["javascript:alert(1)", "file:///var/log/mast.log", "data:text/html;base64,AAAA", "ftp://x.test/a"] {
            assert!(matches!(check(url, "click", &none()), LinkDecision::Blocked { .. }), "{url}");
        }
        let long = format!("https://ok.test/{}", "a".repeat(MAX_URL_CHARS));
        assert!(matches!(check(&long, "report", &none()), LinkDecision::Blocked { .. }));
        assert!(matches!(check("not a url", "x", &none()), LinkDecision::Blocked { .. }));
    }

    #[test]
    fn an_artifact_link_opens_in_mast() {
        assert_eq!(
            check("mast-artifact:9a9b527b", "P1 design", &none()),
            LinkDecision::OpenInMast { url: "mast-artifact:9a9b527b".into() }
        );
        assert!(matches!(check("mast-artifact:", "x", &none()), LinkDecision::Blocked { .. }));
    }

    #[test]
    fn a_punycode_host_warns_even_when_trusted() {
        let raw = idna::domain_to_ascii("gíthub.com").unwrap();
        assert!(raw.starts_with("xn--"));
        let mut trusted = none();
        trust(&mut trusted, &raw);
        let LinkDecision::Confirm(c) = check("https://gíthub.com/acme", "acme", &trusted) else { panic!() };
        assert_eq!(c.host, raw);
        assert!(matches!(&c.warnings[0], Warning::Lookalike { decoded, raw: r } if decoded == "gíthub.com" && *r == raw));
        assert!(c.warnings[0].severe());
        assert!(!c.can_trust);
    }

    #[test]
    fn a_user_name_shows_the_real_host() {
        let c = confirm("https://github.com@evil.test/login", "github.com login");
        assert_eq!(c.host, "evil.test");
        assert!(c.warnings.contains(&Warning::UserName { user: "github.com".into() }));
        assert!(c.warnings.contains(&Warning::TextHost { text_host: "github.com".into() }));
        assert_eq!(c.before_host, "https://github.com@");
        assert_eq!(c.after_host, "/login");
        assert_eq!(c.warnings[0].message(&c.host), "The link starts with \u{201c}github.com@\u{201d}, but it goes to evil.test.");
    }

    #[test]
    fn plain_http_is_not_encrypted_even_on_a_trusted_host() {
        let c = confirm("http://github.com/acme", "acme");
        assert_eq!(c.warnings, vec![Warning::NotEncrypted]);
        assert!(!c.can_trust);
    }

    #[test]
    fn link_text_naming_another_host_warns() {
        let c = confirm("https://evil.test/acme/api", "github.com/acme/api");
        assert_eq!(c.warnings, vec![Warning::TextHost { text_host: "github.com".into() }]);
        assert_eq!(c.warnings[0].message(&c.host), "The link text says github.com, but it goes to evil.test.");
        // Text that isn't a host, or names the same site, doesn't.
        assert!(matches!(check("https://github.com/acme/api", "www.github.com/acme", &none()), LinkDecision::Open { .. }));
        assert!(matches!(check("https://github.com/acme/api", "the api repo", &none()), LinkDecision::Open { .. }));
        assert!(matches!(check("https://github.com/x", "v1.2", &none()), LinkDecision::Open { .. }));
    }

    #[test]
    fn a_file_name_in_the_link_text_is_not_a_host() {
        for text in ["README.md", "lib.rs", "Cargo.toml", "view.rs", "package.json"] {
            let url = format!("https://github.com/acme/api/blob/main/{text}");
            assert!(matches!(check(&url, text, &none()), LinkDecision::Open { .. }), "{text}");
        }
        // On an untrusted host the confirm still offers "Don't ask again".
        let c = confirm("https://git.acme.test/api/README.md", "README.md");
        assert!(c.warnings.is_empty());
        assert!(c.can_trust);
        // With a scheme or a path, the first part is still read as a host.
        assert_eq!(text_host("https://evil.md/x"), Some("evil.md".into()));
        assert_eq!(text_host("evil.rs/login"), Some("evil.rs".into()));
        assert_eq!(text_host("github.com"), Some("github.com".into()));
    }
}
