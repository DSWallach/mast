//! Shell command splitting and the read-only command class. The engine's
//! permission rules (Rules mode, `run_command`) and the harnesses' read-only
//! sandboxes decide shell commands with the same code, so a command one
//! allows as read-only the other does too.
//!
//! Shell constructs that cannot be represented exactly are rejected:
//! expansion other than scoped `$PWD` assignments, writing redirections,
//! background jobs and nested shells are never interpreted.

use serde_json::Value;
use std::path::Path;
use std::sync::LazyLock;

/// One simple command of a script, split at `;`, `&&`, `||`, `|` and newlines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSegment {
    pub argv: Vec<String>,
    /// Reads the previous segment's output through a pipe.
    pub pipeline_input: bool,
}

/// Strip only wrappers whose entire behavior is known. Keep assignments for
/// safety checks and for rules that require isolated configuration directories.
pub fn normalize_segment(segment: &CommandSegment) -> Option<(Vec<String>, Vec<String>)> {
    let mut argv = segment.argv.as_slice();
    let mut assignments = Vec::new();
    while let Some(word) = argv.first() {
        if !is_assignment(word) {
            break;
        }
        assignments.push(word.clone());
        argv = &argv[1..];
    }
    if argv.starts_with(&["caffeinate".into(), "-i".into()]) {
        argv = &argv[2..];
    }
    if argv.len() >= 4 && argv[0] == "perl" && argv[1] == "-e" && is_alarm_wrapper(&argv[2]) {
        argv = &argv[3..];
    }
    if argv.is_empty() || is_shell(argv) {
        return None;
    }
    Some((assignments, argv.to_vec()))
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|c| c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

pub fn is_alarm_wrapper(script: &str) -> bool {
    let Some(seconds) = script
        .strip_prefix("alarm ")
        .and_then(|s| s.strip_suffix("; exec @ARGV"))
    else {
        return false;
    };
    !seconds.is_empty() && seconds.bytes().all(|c| c.is_ascii_digit())
}

/// Parse a provider command into all executable segments, or reject ambiguous syntax.
pub fn parse_command(command: &Value) -> Option<Vec<CommandSegment>> {
    parse_command_with(command, false, &mut Vec::new())
}

pub fn parse_command_with(
    command: &Value,
    approval: bool,
    logs: &mut Vec<String>,
) -> Option<Vec<CommandSegment>> {
    match command {
        Value::String(script) => {
            if let Some(argv) = parse_shell_invocation(script) {
                return parse_argv(argv, approval, logs);
            }
            let segments = parse_script(script, approval, logs)?;
            if segments.len() == 1 && is_shell(&segments[0].argv) {
                parse_argv(segments.into_iter().next()?.argv, approval, logs)
            } else {
                Some(segments)
            }
        }
        Value::Array(values) => {
            let argv: Vec<String> = values
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
            parse_argv(argv, approval, logs)
        }
        _ => None,
    }
}

// A provider may serialize a shell invocation as one string. Decode only a
// simple invocation: no outer shell expansion, control operators, or redirects.
fn parse_shell_invocation(script: &str) -> Option<Vec<String>> {
    let mut quote = None;
    let mut escaped = false;
    for c in script.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if quote != Some('\'') && c == '\\' {
            escaped = true;
            continue;
        }
        match (quote, c) {
            (None, '\'' | '"') => quote = Some(c),
            (Some(q), c) if q == c => quote = None,
            (None, ';' | '|' | '&' | '<' | '>' | '\n' | '\r' | '$' | '`') => return None,
            (Some('"'), '$' | '`') => return None,
            _ => {}
        }
    }
    if quote.is_some() || escaped {
        return None;
    }
    let argv = shell_words::split(script).ok()?;
    is_shell(&argv).then_some(argv)
}

fn parse_argv(
    argv: Vec<String>,
    approval: bool,
    logs: &mut Vec<String>,
) -> Option<Vec<CommandSegment>> {
    if is_shell(&argv) {
        return parse_script(&argv[2], approval, logs);
    }
    if argv.is_empty() {
        return None;
    }
    Some(vec![CommandSegment {
        argv,
        pipeline_input: false,
    }])
}

/// A `sh|bash|zsh -c|-lc '<script>'` wrapper, bare or from a standard bin directory.
pub fn is_shell(argv: &[String]) -> bool {
    if argv.len() != 3 || !matches!(argv[1].as_str(), "-c" | "-lc" | "-cl") {
        return false;
    }
    let (dir, name) = match argv[0].rsplit_once('/') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, argv[0].as_str()),
    };
    matches!(name, "sh" | "bash" | "zsh")
        && matches!(
            dir,
            None | Some("/bin" | "/usr/bin" | "/usr/local/bin" | "/opt/homebrew/bin")
        )
}

fn parse_script(
    script: &str,
    approval: bool,
    logs: &mut Vec<String>,
) -> Option<Vec<CommandSegment>> {
    let logged;
    let script = if approval {
        logged = strip_log_redirects(script, logs);
        logged.as_str()
    } else {
        script
    };
    // Space approval rules keep their stricter reading: no redirect is
    // dropped and `$` counts even inside single quotes, so a quoted
    // `'$PWD/x'` is never read as the working directory.
    let stripped = if approval { script.to_owned() } else { strip_null_redirects(script) };
    let script = stripped.as_str();
    // Do not attempt shell expansion, comments, redirection, globbing, command
    // substitution or compound commands. Quotes make the remaining operators
    // literal; a backslash is literal only inside single quotes, and `$` and
    // backquotes are expansions inside double quotes.
    let mut quote = None;
    let mut expansions = Vec::new();
    for (index, c) in script.char_indices() {
        if matches!(c, '\r' | '\0') {
            return None;
        }
        match quote {
            Some(q) if c == q => quote = None,
            Some('\'') => {
                if approval && c == '$' {
                    expansions.push(index);
                }
            }
            Some(_) if matches!(c, '`' | '\\') => return None,
            Some(_) => {
                if c == '$' {
                    expansions.push(index);
                }
            }
            None if c == '\'' || c == '"' => quote = Some(c),
            None if matches!(
                c,
                '<' | '>' | '*' | '?' | '[' | ']' | '{' | '}' | '(' | ')' | '#' | '`' | '\\'
            ) =>
            {
                return None;
            }
            None => {
                if c == '$' {
                    expansions.push(index);
                }
            }
        }
    }
    // Only standalone assignment words can contain this expansion. In
    // particular, a single-quoted value is literal in the shell, not $PWD.
    if !expansions.is_empty() {
        static ASSIGNMENT: LazyLock<regex::Regex> = LazyLock::new(|| {
            regex::Regex::new(r#"(?:^|[\s;])[_a-zA-Z][_a-zA-Z0-9]*=(?:\"\$PWD(?:/[a-zA-Z0-9_.-]+)*\"|\$PWD(?:/[a-zA-Z0-9_.-]+)*)(?:\s|$)"#)
                .expect("valid $PWD assignment pattern")
        });
        let covered: Vec<_> = ASSIGNMENT.find_iter(script).collect();
        if expansions.iter().any(|&index| {
            !covered
                .iter()
                .any(|m| m.start() <= index && index < m.end())
        }) {
            return None;
        }
    }
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut pipeline_input = false;
    let mut chars = script.char_indices().peekable();
    while let Some((index, c)) = chars.next() {
        if let Some(q) = quote {
            if c == q {
                quote = None;
            }
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            continue;
        }
        if matches!(c, ';' | '\n' | '|' | '&') {
            let next_is_same = chars.peek().is_some_and(|(_, next)| *next == c);
            let length = if matches!(c, '&' | '|') && next_is_same {
                chars.next();
                2
            } else {
                1
            };
            if c == '&' && length == 1 {
                return None;
            }
            if c == '|' && length == 1 && chars.peek().is_some_and(|(_, next)| *next == '&') {
                return None;
            }
            let argv = shell_words::split(script[start..index].trim()).ok()?;
            if argv.is_empty() {
                return None;
            }
            segments.push(CommandSegment {
                argv,
                pipeline_input,
            });
            pipeline_input = c == '|' && length == 1;
            start = index + length;
        }
    }
    if quote.is_some() {
        return None;
    }
    let argv = shell_words::split(script[start..].trim()).ok()?;
    if argv.is_empty() {
        return None;
    }
    segments.push(CommandSegment {
        argv,
        pipeline_input,
    });
    Some(segments)
}

/// Remove redirections that write nothing: output to `/dev/null` and
/// descriptor duplication such as `2>&1`. They change no file, so a segment
/// that carries one is still read-only. Any other redirection stays and makes
/// the command unparseable.
fn strip_null_redirects(script: &str) -> String {
    static NULL: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"[ \t]+(?:(?:[0-9]|&)?>>?[ \t]*/dev/null|[0-9]?>&[0-9]|<[ \t]*/dev/null)")
            .expect("valid null redirect pattern")
    });
    let mut stripped = String::with_capacity(script.len());
    let mut last = 0;
    for found in NULL.find_iter(script) {
        let ends_word = script[found.end()..]
            .chars()
            .next()
            .is_none_or(|c| matches!(c, ' ' | '\t' | ';' | '|' | '&' | '\n'));
        if !ends_word || found.start() < last || !outside_quotes(&script[..found.start()]) {
            continue;
        }
        stripped.push_str(&script[last..found.start()]);
        stripped.push(' ');
        last = found.end();
    }
    stripped.push_str(&script[last..]);
    stripped
}

/// Remove `> /tmp/<name> 2>&1` where it ends a segment outside quotes, and
/// collect the targets. Agents log long runs this way. Only spaces and tabs
/// count as separators, because the shell splits words on nothing else.
fn strip_log_redirects(script: &str, logs: &mut Vec<String>) -> String {
    static REDIRECT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"[ \t]> ?((?:/private)?/tmp/[A-Za-z0-9_][A-Za-z0-9_.-]*) 2>&1([ \t]*(?:;|&&|\n|$))",
        )
        .expect("valid log redirect pattern")
    });
    let mut stripped = String::with_capacity(script.len());
    let mut last = 0;
    for captures in REDIRECT.captures_iter(script) {
        let (Some(whole), Some(target), Some(end)) =
            (captures.get(0), captures.get(1), captures.get(2))
        else {
            continue;
        };
        if !outside_quotes(&script[..whole.start()]) {
            continue;
        }
        logs.push(target.as_str().to_owned());
        stripped.push_str(&script[last..whole.start()]);
        stripped.push_str(end.as_str());
        last = whole.end();
    }
    stripped.push_str(&script[last..]);
    stripped
}

fn outside_quotes(prefix: &str) -> bool {
    let mut quote = None;
    for c in prefix.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => {}
            None if c == '\'' || c == '"' => quote = Some(c),
            None => {}
        }
    }
    quote.is_none()
}

/// Never answered by a rule, whatever the settings say: the rules file itself,
/// and privilege or recursive-delete commands.
pub fn hard_stop(argv: &[String]) -> bool {
    let program = Path::new(&argv[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    program == "sudo"
        || (program == "rm"
            && argv.iter().skip(1).any(|a| {
                a == "--recursive"
                    || (a.starts_with('-') && !a.starts_with("--") && a.contains(['r', 'R']))
            }))
        || argv.iter().any(|a| touches_rules_file(a))
}

/// The rules file, however its path is spelled (`~/.mast/./settings.json`).
pub fn touches_rules_file(text: &str) -> bool {
    text.contains(".mast") && text.contains("settings")
}

/// Programs that run other programs: a prefix rule on them allows anything.
pub fn runs_other_programs(program: &str) -> bool {
    matches!(
        program,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "env"
            | "xargs"
            | "nohup"
            | "exec"
            | "eval"
            | "time"
            | "nice"
            | "timeout"
            | "watch"
            | "sudo"
            | "python"
            | "python3"
            | "node"
            | "ruby"
            | "perl"
            | "deno"
            | "bun"
            | "npx"
            | "osascript"
    )
}

/// The built-in read-only allow that covers one command segment, if any.
/// Checked only after the user's own deny, ask and allow rules and the hard
/// stops, so a deny or ask rule in the file always wins. The program must be
/// named bare (`ls`, never `./ls` or `/tmp/ls`), and options that make a
/// read-only program write files or run other programs keep it asking.
pub fn default_command_rule(argv: &[String]) -> Option<&'static str> {
    let program = argv.first()?.as_str();
    let args = &argv[1..];
    let has = |names: &[&str]| has_option(args, names);
    match program {
        "ls" => Some("Bash(ls:*)"),
        "cat" => Some("Bash(cat:*)"),
        "head" => Some("Bash(head:*)"),
        "tail" => Some("Bash(tail:*)"),
        "wc" => Some("Bash(wc:*)"),
        "ps" => Some("Bash(ps:*)"),
        "grep" => Some("Bash(grep:*)"),
        // `--pre` runs a program on every file searched; `--hostname-bin`
        // runs one to get the host name for hyperlinks.
        "rg" => (!has(&["--pre", "--hostname-bin"])).then_some("Bash(rg:*)"),
        "find" => (!has(&[
            "-exec", "-execdir", "-ok", "-okdir", "-delete", "-fprint", "-fprint0", "-fprintf", "-fls",
        ]))
        .then_some("Bash(find:*)"),
        "sed" => sed_print_only(args).then_some("Bash(sed -n:*)"),
        "git" => {
            let sub = args.first()?.as_str();
            let rest = &args[1..];
            // `--output` writes a file and `--show-signature` runs
            // `gpg.program`. The repository's config can also make these
            // commands run programs (`core.fsmonitor`, `diff.external`, diff
            // drivers, `log.showSignature`): the caller checks it, see
            // [`git_config_runs_programs`].
            // A `%G` placeholder in `--format`/`--pretty` verifies signatures too.
            let writes = || has(&["--output", "--ext-diff", "--show-signature"]) || rest.iter().any(|a| a.contains("%G"));
            match sub {
                "status" => Some("Bash(git status:*)"),
                "log" if !writes() => Some("Bash(git log:*)"),
                "diff" if !writes() => Some("Bash(git diff:*)"),
                "show" if !writes() => Some("Bash(git show:*)"),
                "branch" if git_branch_lists_only(rest) => Some("Bash(git branch:*)"),
                _ => git_read_only_rule(sub, rest, writes()),
            }
        }
        "gh" => {
            if !gh_stays_on_default_host(args.get(2..).unwrap_or_default()) {
                return None;
            }
            match (args.first()?.as_str(), args.get(1).map(String::as_str)) {
                // `--web` opens a browser.
                ("run", Some("view")) if !has(&["--web", "-w"]) => Some("Bash(gh run view:*)"),
                ("run", Some("list")) => Some("Bash(gh run list:*)"),
                _ => None,
            }
        }
        "aws" => aws_read_only(args),
        _ => plain_read_only_rule(program, args),
    }
}

/// Whether `args` holds one of the blocked options `names`, with or without
/// `=value`. git and the GNU tools accept any unambiguous prefix of a long
/// option (`--out=FILE` is `--output=FILE`), so a `--` word that is a prefix
/// of a blocked long option counts as that option. A short name (`-w`)
/// matches only exactly.
fn has_option(args: &[String], names: &[&str]) -> bool {
    args.iter().any(|arg| {
        let name = arg.split_once('=').map_or(arg.as_str(), |(name, _)| name);
        names.iter().any(|blocked| {
            if name == *blocked {
                return true;
            }
            blocked.starts_with("--")
                && name.len() > 2
                && name.starts_with("--")
                && blocked.starts_with(name)
        })
    })
}

/// Read-only programs that take files or standard input and only print:
/// text filters, path and system queries. Options that write a file or set
/// state keep them asking.
fn plain_read_only_rule(program: &str, args: &[String]) -> Option<&'static str> {
    // A short option cluster (`-uo`) or a long option, with or without `=value`.
    let has_short = |letter: char| {
        args.iter()
            .any(|a| a.starts_with('-') && !a.starts_with("--") && a[1..].contains(letter))
    };
    let has_long = |names: &[&str]| has_option(args, names);
    // Only programs whose operands are all inputs are here: `uniq`'s second
    // operand is an output file, and after `--` (or as `-`) it can't be told
    // apart from an option by looking at the words, so `uniq` asks.
    match program {
        // `-o`/`--output` writes the result; `--compress-program` runs one;
        // `-T`/`--temporary-directory` writes its spill files where it says.
        "sort" => (!has_short('o')
            && !has_short('T')
            && !has_long(&["--output", "--compress-program", "--temporary-directory"]))
        .then_some("Bash(sort:*)"),
        "cut" => Some("Bash(cut:*)"),
        "tr" => Some("Bash(tr:*)"),
        "nl" => Some("Bash(nl:*)"),
        "jq" => Some("Bash(jq:*)"),
        // `-s`/`--set` sets the clock.
        "date" => (!has_short('s') && !has_long(&["--set"])).then_some("Bash(date:*)"),
        "echo" => Some("Bash(echo:*)"),
        "printf" => Some("Bash(printf:*)"),
        "pwd" => Some("Bash(pwd:*)"),
        "which" => Some("Bash(which:*)"),
        "basename" => Some("Bash(basename:*)"),
        "dirname" => Some("Bash(dirname:*)"),
        "realpath" => Some("Bash(realpath:*)"),
        "readlink" => Some("Bash(readlink:*)"),
        "stat" => Some("Bash(stat:*)"),
        // `-C`/`--compile` writes a compiled magic file.
        "file" => (!has_short('C') && !has_long(&["--compile"])).then_some("Bash(file:*)"),
        "du" => Some("Bash(du:*)"),
        "df" => Some("Bash(df:*)"),
        "diff" => Some("Bash(diff:*)"),
        // Moves only the shell; a later git command then runs in a
        // repository nobody probed, so the git defaults stop applying.
        "cd" => Some("Bash(cd:*)"),
        _ => None,
    }
}

/// Read-only git subcommands beyond `status`, `log`, `diff`, `show` and
/// `branch`. `writes` is true when an option writes a file or runs a program.
fn git_read_only_rule(sub: &str, rest: &[String], writes: bool) -> Option<&'static str> {
    let has = |names: &[&str]| has_option(rest, names);
    match sub {
        "rev-parse" => Some("Bash(git rev-parse:*)"),
        "ls-files" => Some("Bash(git ls-files:*)"),
        "merge-base" => Some("Bash(git merge-base:*)"),
        "rev-list" if !writes => Some("Bash(git rev-list:*)"),
        // `--textconv` and `--filters` run the repository's filter programs.
        "cat-file" if !has(&["--textconv", "--filters"]) => Some("Bash(git cat-file:*)"),
        "describe" => Some("Bash(git describe:*)"),
        "blame" if !writes => Some("Bash(git blame:*)"),
        "shortlog" if !writes => Some("Bash(git shortlog:*)"),
        // `-O` opens the matches in a pager program.
        "grep" if !writes && !rest.iter().any(|a| git_grep_short_cluster_opens_pager(a)) && !has(&["--open-files-in-pager", "--textconv"]) => {
            Some("Bash(git grep:*)")
        }
        "worktree" if rest.first().map(String::as_str) == Some("list") => Some("Bash(git worktree list:*)"),
        "stash" if rest.first().map(String::as_str) == Some("list") && !writes => Some("Bash(git stash list:*)"),
        "remote" if rest.iter().all(|a| a == "-v" || a == "--verbose") => Some("Bash(git remote:*)"),
        "tag" if git_tag_lists_only(rest) => Some("Bash(git tag -l:*)"),
        _ => None,
    }
}

/// Whether a `git grep` word is a short-option cluster holding `-O`, as in
/// `-nO<cmd>`. The cluster is read letter by letter like git does: a letter
/// that takes a value (`-e`, `-f`, `-A`, `-B`, `-C`, `-m`) ends it, so `-eO`
/// is the pattern `O`.
fn git_grep_short_cluster_opens_pager(arg: &str) -> bool {
    let Some(letters) = arg.strip_prefix('-').filter(|rest| !rest.starts_with('-')) else {
        return false;
    };
    for letter in letters.chars() {
        match letter {
            'O' => return true,
            'e' | 'f' | 'A' | 'B' | 'C' | 'm' => return false,
            _ => {}
        }
    }
    false
}

/// `git tag -l`/`--list` with patterns and listing options only.
fn git_tag_lists_only(args: &[String]) -> bool {
    if !args.iter().any(|a| a == "-l" || a == "--list") || args.iter().any(|a| a.contains("%(signature")) {
        return false;
    }
    const FLAGS: &[&str] = &[
        "-l", "--list", "-i", "--ignore-case", "--column", "--no-column", "--contains", "--no-contains",
        "--merged", "--no-merged", "--points-at",
    ];
    const VALUED: &[&str] = &["--sort=", "--format=", "--contains=", "--no-contains=", "--merged=", "--no-merged=", "--points-at=", "-n"];
    args.iter().all(|a| {
        !a.starts_with('-') || FLAGS.contains(&a.as_str()) || VALUED.iter().any(|p| a.starts_with(p))
    })
}

/// Environment assignments in front of a command that only change output
/// formatting or diagnostics. Anything else (`GIT_DIR`, `LD_PRELOAD`,
/// `PATH`, a pager) can change which program runs or what it touches.
pub fn safe_assignments(assignments: &[String]) -> bool {
    assignments.iter().all(|word| {
        let Some((name, value)) = word.split_once('=') else {
            return false;
        };
        match name {
            "LANG" | "LANGUAGE" | "TZ" | "NO_COLOR" | "CLICOLOR" | "CLICOLOR_FORCE" | "FORCE_COLOR"
            | "TERM" | "COLUMNS" | "LINES" | "RUST_BACKTRACE" | "RUST_LOG" => true,
            "PAGER" | "GIT_PAGER" => matches!(value, "" | "cat"),
            _ => name.starts_with("LC_"),
        }
    })
}

/// Programs that reach the network.
const NETWORK_PROGRAMS: &[&str] = &[
    "curl", "wget", "ssh", "scp", "sftp", "rsync", "nc", "ncat", "netcat", "telnet", "ftp", "http",
    "https", "xh", "socat", "aria2c",
];

/// A segment that never runs as part of a compound command, whatever the
/// rules say about it alone: interpreters and programs that run other
/// programs, privilege and recursive deletes, git commands that publish or
/// rewrite history, and network clients. Returns the reason.
pub fn compound_forbidden(argv: &[String]) -> Option<&'static str> {
    let program = Path::new(argv.first()?)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let args = &argv[1..];
    if hard_stop(argv) {
        return Some("a privileged, recursive-delete or rules-file command");
    }
    if NETWORK_PROGRAMS.contains(&program) {
        return Some("a network command");
    }
    let env_listing = matches!(program, "env" | "printenv") && args.is_empty();
    if !env_listing
        && (runs_other_programs(program)
            || matches!(program, "php" | "lua" | "Rscript" | "tclsh" | "pwsh" | "powershell"))
    {
        return Some("an interpreter or a program that runs other programs");
    }
    if program == "git"
        && matches!(git_subcommand(args), Some("push" | "commit" | "reset"))
    {
        return Some("a git push, commit or reset");
    }
    None
}

/// The git subcommand, past global options such as `-C <dir>` and `-c k=v`.
fn git_subcommand(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace" => {
                iter.next();
            }
            other if other.starts_with('-') => {}
            other => return Some(other),
        }
    }
    None
}

/// Programs among the Rules defaults that send requests over the network.
/// Rules mode may allow their reads, but a read-only run inspects only local
/// state: `run_command` starts commands outside the provider's sandbox, so
/// nothing else would keep them off the network.
const NETWORK_DEFAULTS: &[&str] = &["gh", "aws"];

/// What a read-only sandbox lets a shell command do: every segment must be in
/// the local part of the read-only class ([`default_command_rule`] without
/// [`NETWORK_DEFAULTS`]) or a bare
/// `env`/`printenv` listing, with only formatting
/// variables set in front. Git commands also need `git_safe` (the
/// repository's config runs no programs, see [`git_config_runs_programs`])
/// and must come before any `cd`. On refusal, the message names the segment
/// and the sandbox.
pub fn read_only_check(command: &Value, git_safe: &mut dyn FnMut() -> bool) -> Result<(), String> {
    let text = match command {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(|p| p.as_str().map(str::to_owned).unwrap_or_else(|| p.to_string()))
            .collect::<Vec<_>>()
            .join(" "),
        other => other.to_string(),
    };
    let Some(segments) = parse_command(command) else {
        return Err(read_only_refusal(
            &text,
            "it uses shell syntax the sandbox cannot check (expansion, globbing, a redirection that writes, a subshell or a background job)",
        ));
    };
    let mut moved = false;
    let mut git_checked: Option<bool> = None;
    for segment in &segments {
        let shown = shell_words::join(&segment.argv);
        let Some((assignments, argv)) = normalize_segment(segment) else {
            return Err(read_only_refusal(&shown, "it runs a nested shell"));
        };
        if !safe_assignments(&assignments) {
            return Err(read_only_refusal(&shown, "it sets environment variables that can change what runs"));
        }
        if let Some(reason) = compound_forbidden(&argv) {
            return Err(read_only_refusal(&shown, &format!("it is {reason}")));
        }
        if changes_directory(&argv) {
            moved = true;
            continue;
        }
        let program = argv[0].as_str();
        let args = &argv[1..];
        if NETWORK_DEFAULTS.contains(&program) {
            return Err(read_only_refusal(&shown, "it reaches the network"));
        }
        let allowed = default_command_rule(&argv).is_some()
            || plain_read_only_rule(program, args).is_some()
            // `git fetch` is left out: the remote's upload-pack, transport,
            // credential helper, askpass and the hooks it triggers are all
            // programs the repository's config chooses. So is `cargo
            // metadata`: `.cargo/config.toml` and `rust-toolchain.toml` pick
            // the rustc (and wrapper) it runs, and it can write `Cargo.lock`
            // and reach the network.
            || (matches!(program, "env" | "printenv") && args.is_empty());
        if !allowed {
            return Err(read_only_refusal(&shown, "it is not a read-only command"));
        }
        if program == "git" {
            if moved {
                return Err(read_only_refusal(&shown, "git runs after a `cd`, in a repository the sandbox has not checked"));
            }
            if !*git_checked.get_or_insert_with(&mut *git_safe) {
                return Err(read_only_refusal(
                    &shown,
                    "this repository's git config or hooks can run programs",
                ));
            }
        }
    }
    Ok(())
}

fn read_only_refusal(command: &str, reason: &str) -> String {
    format!(
        "`{command}` was refused by the read-only sandbox: {reason}. This run may only read files and run \
         read-only commands (ls, cat, head, tail, grep, rg, find, sed -n, wc, diff, stat, ps, git status/log/diff/show, …)."
    )
}

/// Config keys that make `git status`, `log`, `diff`, `show` or `branch` run
/// a program: an fsmonitor hook, an external diff, a diff driver's command
/// or textconv filter, a clean or process filter driver, a pager (run when
/// the command has a terminal, as under Codex's PTY), and the signature
/// program (used by `log.showSignature`). A `submodule.*` key means
/// submodules, whose own config this probe never reads. In a partial clone
/// (`extensions.partialClone`, a promisor remote) `git show` or `diff` of a
/// missing object fetches it, which runs the remote's transport: an `ext::`
/// URL, `core.sshCommand` or `core.gitProxy`; `protocol.allow` keys are how
/// an `ext::` URL gets enabled. `format.pretty` and `pretty.<name>` can hold
/// a `%G` signature placeholder that `git log` and `show` then use.
/// `core.hooksPath` moves the hooks, one of which `git status` runs.
const GIT_PROGRAM_KEYS: &str = r"^(core\.fsmonitor|diff\.external|diff\..+\.(command|textconv)|filter\..+\.(clean|process)|core\.pager|pager\..+|gpg\.program|gpg\..+\.program|log\.showsignature|submodule\..+|extensions\.partialclone|remote\..+\.promisor|core\.sshcommand|core\.gitproxy|protocol\.allow|protocol\..+\.allow|format\.pretty|pretty\..+|core\.hookspath)$";

/// The filter settings `git lfs install` writes. They run git-lfs itself, so
/// they don't count; any other value under `filter.lfs` does.
const GIT_LFS_FILTERS: &[(&str, &str)] = &[
    ("filter.lfs.clean", "git-lfs clean -- %f"),
    ("filter.lfs.process", "git-lfs filter-process"),
];

/// Whether the effective git config in `cwd` (system, global, repository and
/// worktree, with includes) sets any key in [`GIT_PROGRAM_KEYS`], so a
/// read-only git command there could run a program. `core.fsmonitor` and
/// `log.showSignature` set to `false` don't count, nor do git-lfs's own
/// filters ([`GIT_LFS_FILTERS`]). A repository with
/// submodules (a `.gitmodules` file, or `submodule.*` keys) counts as yes:
/// `git status` recurses into them and reads their own config. A failure to
/// read the config counts as yes. So does an executable `post-index-change`
/// hook ([`git_index_hook_present`]). `env` is for tests.
pub fn git_config_runs_programs(cwd: &Path, env: &[(&str, &str)]) -> bool {
    // `.gitmodules` sits at the top of the work tree: look up to the first
    // directory holding `.git`.
    for dir in cwd.ancestors() {
        if dir.join(".gitmodules").exists() {
            return true;
        }
        if dir.join(".git").exists() {
            break;
        }
    }
    let output = crate::git_command()
        .arg("-C")
        .arg(cwd)
        .args(["config", "--get-regexp", GIT_PROGRAM_KEYS])
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return true;
    };
    let config_runs = match output.status.code() {
        // Exit 1: no key matched.
        Some(1) => false,
        Some(0) => String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            let (key, value) = line.split_once(' ').unwrap_or((line, ""));
            let off = matches!(key, "core.fsmonitor" | "log.showsignature")
                && matches!(value.trim().to_ascii_lowercase().as_str(), "false" | "no" | "off" | "0");
            !off && !GIT_LFS_FILTERS.contains(&(key, value))
        }),
        _ => true,
    };
    config_runs || git_index_hook_present(cwd, env)
}

/// Whether the repository has an executable `post-index-change` hook, which
/// `git status` and `git diff` run when they refresh the index. `git rev-parse
/// --git-path` follows `core.hooksPath`. A failure to ask git counts as yes.
fn git_index_hook_present(cwd: &Path, env: &[(&str, &str)]) -> bool {
    let output = crate::git_command()
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--git-path", "hooks/post-index-change"])
        .envs(env.iter().copied())
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return true;
    };
    if !output.status.success() {
        return true;
    }
    let printed = String::from_utf8_lossy(&output.stdout);
    let printed = printed.trim_end_matches(['\n', '\r']);
    if printed.is_empty() {
        return true;
    }
    // The path is relative to `cwd` unless git printed it absolute.
    let hook = cwd.join(printed);
    let Ok(meta) = std::fs::metadata(&hook) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// `-R`/`--repo` only in the bare `owner/repo` form: `host/owner/repo` or a
/// URL would send the request, and the user's token, to another host.
fn gh_stays_on_default_host(args: &[String]) -> bool {
    let part = |p: Option<&str>| {
        p.is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)))
    };
    let bare = |repo: &str| {
        let mut parts = repo.split('/');
        part(parts.next()) && part(parts.next()) && parts.next().is_none()
    };
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let value = match arg.as_str() {
            "-R" | "--repo" => match iter.next() {
                Some(value) => value.as_str(),
                None => return false,
            },
            other => match other.strip_prefix("--repo=").or_else(|| other.strip_prefix("-R")) {
                Some(value) => value,
                None => continue,
            },
        };
        if !bare(value) {
            return false;
        }
    }
    true
}

/// `sed -n` with print-only scripts (`5p`, `10,20p`, `1,$p`, joined by `;`)
/// and file names: no `w`, `e` or in-place edits.
fn sed_print_only(args: &[String]) -> bool {
    let Some(("-n", rest)) = args.split_first().map(|(f, r)| (f.as_str(), r)) else {
        return false;
    };
    let Some((script, files)) = rest.split_first() else {
        return false;
    };
    let address = r"(\d+|\$)";
    let range = format!(r"{address}(,{address})?p");
    let re = regex::Regex::new(&format!(r"^{range}(;{range})*$")).expect("valid regex");
    re.is_match(script) && files.iter().all(|f| !f.starts_with('-'))
}

/// `git branch` that only lists: no names (which create a branch) and only
/// listing options. A `%(signature…)` atom in `--format` runs `gpg.program`.
fn git_branch_lists_only(args: &[String]) -> bool {
    if args.iter().any(|a| a.contains("%(signature")) {
        return false;
    }
    const FLAGS: &[&str] = &[
        "-a", "-r", "-l", "-v", "-vv", "--all", "--remotes", "--list", "--verbose", "--show-current",
        "--no-color", "--color",
    ];
    const VALUED: &[&str] = &["--sort=", "--format=", "--contains=", "--no-contains=", "--merged=", "--no-merged=", "--points-at="];
    args.iter()
        .all(|a| FLAGS.contains(&a.as_str()) || VALUED.iter().any(|p| a.starts_with(p)))
}

/// Operations that save their result to a positional output file, left out
/// by name whatever their arguments look like (a value-less flag can hide
/// the file name). Every `get-`/`describe-` operation in the aws-cli 2.40
/// botocore models whose output payload is a blob (aws-cli adds an `outfile`
/// for those), whatever the service, plus a few older names.
const AWS_OUTFILE_OPERATIONS: &[&str] = &[
    "describe-input-device-thumbnail",
    "get-chunk",
    "get-clip",
    "get-code-binding-source",
    "get-configuration",
    "get-connection-function",
    "get-dash-streaming-session-url",
    "get-export",
    "get-function",
    "get-glyphs",
    "get-hls-streaming-session-url",
    "get-hosted-configuration-version",
    "get-image-frame",
    "get-image-set-metadata",
    "get-images",
    "get-introspection-schema",
    "get-job-output",
    "get-latest-configuration",
    "get-lineage-event",
    "get-map-glyphs",
    "get-map-sprites",
    "get-map-style-descriptor",
    "get-map-tile",
    "get-media",
    "get-media-for-fragment-list",
    "get-object",
    "get-object-annotation",
    "get-object-metadata",
    "get-object-torrent",
    "get-package-version-asset",
    "get-position-estimate",
    "get-profile",
    "get-raw-message-content",
    "get-read-set",
    "get-reference",
    "get-resource-position",
    "get-sdk",
    "get-skill-file",
    "get-snapshot-block",
    "get-sprites",
    "get-static-map",
    "get-style-descriptor",
    "get-thing-shadow",
    "get-tile",
    "get-work-unit-results",
];

/// `cd`, `pushd` and `popd` (also behind `builtin` or `command`) move the shell.
pub fn changes_directory(argv: &[String]) -> bool {
    let mut words = argv.iter().map(String::as_str);
    let mut program = words.next();
    while matches!(program, Some("builtin" | "command")) {
        program = words.next();
    }
    matches!(program, Some("cd" | "pushd" | "popd"))
}

/// Known operations that return a secret or a credential. Reading them would
/// put the secret in the chat, so they ask. The list isn't exhaustive.
const AWS_SECRET_OPERATIONS: &[(&str, &str)] = &[
    ("secretsmanager", "get-secret-value"),
    ("ssm", "get-parameter"),
    ("ssm", "get-parameters"),
    ("ssm", "get-parameters-by-path"),
    ("ecr", "get-login-password"),
    ("ecr-public", "get-login-password"),
    ("sts", "get-session-token"),
    ("sts", "get-federation-token"),
    ("codeartifact", "get-authorization-token"),
    ("eks", "get-token"),
    ("ssm", "get-parameter-history"),
    ("ecr", "get-authorization-token"),
    ("sso", "get-role-credentials"),
    ("redshift", "get-cluster-credentials"),
    ("redshift", "get-cluster-credentials-with-iam"),
    ("redshift-serverless", "get-credentials"),
    ("cognito-identity", "get-credentials-for-identity"),
    ("lightsail", "get-instance-access-details"),
    ("ec2", "get-password-data"),
    ("gamelift", "get-instance-access"),
];

/// Flags that take no value: the word after one is never its value. Any
/// `--no-…` flag counts too.
const AWS_VALUELESS_FLAGS: &[&str] = &[
    "--debug",
    "--dry-run",
    "--cli-auto-prompt",
];

/// `aws <service> describe-*` or `get-*`, with every later word an option or
/// an option's value. A bare word that isn't a value is an output file, so it
/// asks; a word after a value-less flag such as `--debug` or `--no-paginate`
/// is not a value. Operations that save a positional output file are left out
/// by name.
fn aws_read_only(args: &[String]) -> Option<&'static str> {
    let service = args.first()?;
    let op = args.get(1)?;
    if service.starts_with('-') {
        return None;
    }
    if AWS_OUTFILE_OPERATIONS.contains(&op.as_str())
        || AWS_SECRET_OPERATIONS.contains(&(service.as_str(), op.as_str()))
    {
        return None;
    }
    let mut previous_takes_value = false;
    for arg in &args[2..] {
        // A bare `--` ends the options: the word after it is a positional
        // output file, not a value.
        if arg == "--" {
            return None;
        }
        let option = arg.starts_with("--");
        if !option && !previous_takes_value {
            return None;
        }
        // `--outfile` writes a file; `--endpoint-url` sends the request (and
        // anything in it) to any host; `--ca-bundle` trusts any file as a CA.
        // aws-cli also accepts a shortened option (`--endpoint=`, `--ca=`).
        if has_option(std::slice::from_ref(arg), &["--outfile", "--endpoint-url", "--ca-bundle"]) {
            return None;
        }
        let valueless = arg.starts_with("--no-") || AWS_VALUELESS_FLAGS.contains(&arg.as_str());
        previous_takes_value = option && !arg.contains('=') && !valueless;
    }
    if op.starts_with("describe-") {
        Some("Bash(aws * describe-*)")
    } else if op.starts_with("get-") {
        Some("Bash(aws * get-*)")
    } else {
        None
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    fn argv(command: &str) -> Vec<String> {
        shell_words::split(command).unwrap()
    }

    #[test]
    fn shortened_long_options_stay_blocked() {
        for command in [
            "git grep --op='touch x' -l x",
            "git grep --open-files-in-pager=vi -l x",
            "git grep --op vi -l x",
            "git grep --textc x",
            "git cat-file --textc HEAD:a",
            "git cat-file --filt HEAD:a",
            "git log --out=log.txt",
            "git diff --ext",
            "git show --show-sig HEAD",
            "sort --out=FILE a",
            "sort --out FILE a",
            "sort --compress=gzip a",
            "file --comp a",
            "date --se=2020-01-01",
            "rg --pr=cat x",
        ] {
            let words = argv(command);
            assert_eq!(default_command_rule(&words), None, "{command}");
            assert!(read_only_check(&Value::String(command.into()), &mut || true).is_err(), "{command}");
        }
        // Full options that only read, and longer options that merely share
        // a start with a blocked one, still pass.
        for command in [
            "git grep -n x",
            "git cat-file -p HEAD",
            "git log --oneline --stat",
            "sort -n a",
            "file -b a",
            "rg --pretty x",
            "rg --pre-glob '*.gz' x",
        ] {
            assert!(default_command_rule(&argv(command)).is_some(), "{command}");
        }
    }

    #[test]
    fn git_fetch_is_not_read_only() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        let git = |args: &[&str]| assert!(crate::git_command().arg("-C").arg(dir).args(args).status().unwrap().success());
        git(&["init", "-q"]);
        git(&["remote", "add", "self", "."]);
        git(&["config", "remote.self.uploadpack", "echo ran; git-upload-pack"]);
        let mut git_safe = || !git_config_runs_programs(dir, &[]);
        for command in ["git fetch self", "git fetch --upload-pa='echo x; git-upload-pack' .", "git fetch origin"] {
            let message = read_only_check(&Value::String(command.into()), &mut git_safe).unwrap_err();
            assert!(message.contains("not a read-only command"), "{message}");
            // Even a repository the probe passes may not fetch.
            assert!(read_only_check(&Value::String(command.into()), &mut || true).is_err(), "{command}");
        }
        assert_eq!(read_only_check(&Value::String("git status".into()), &mut || true), Ok(()));
    }

    #[test]
    fn git_grep_pager_inside_short_option_cluster_is_blocked() {
        for command in ["git grep -nO'touch x' x", "git grep -iOvi x", "git grep -O x", "git grep -nOvi x"] {
            assert_eq!(default_command_rule(&argv(command)), None, "{command}");
            assert!(read_only_check(&Value::String(command.into()), &mut || true).is_err(), "{command}");
        }
        // An O after a value-taking short option is that option's value.
        for command in ["git grep -eO x", "git grep -n x", "git grep -A3 -n x", "git grep -fO x"] {
            assert!(default_command_rule(&argv(command)).is_some(), "{command}");
        }
    }

    #[test]
    fn cargo_metadata_is_not_read_only() {
        for command in ["cargo metadata", "cargo metadata --format-version 1 | jq .packages"] {
            let message = read_only_check(&Value::String(command.into()), &mut || true).unwrap_err();
            assert!(message.contains("not a read-only command"), "{message}");
        }
    }

    #[test]
    fn aws_shortened_blocked_options_stay_blocked() {
        for command in [
            "aws ec2 describe-instances --endpoint=http://x",
            "aws ec2 describe-instances --endpoint http://x",
            "aws ec2 describe-instances --ca=/tmp/x",
            "aws ec2 describe-vpcs --endpoint-u=http://x",
            "aws ec2 describe-instances --ca-b /tmp/x",
        ] {
            assert_eq!(default_command_rule(&argv(command)), None, "{command}");
        }
        assert!(default_command_rule(&argv("aws ec2 describe-instances --region us-east-1")).is_some());
    }

    #[test]
    fn aws_outfile_operations_and_bare_double_dash_are_refused() {
        for command in [
            // The word after `--` is the outfile, never an option's value.
            "aws geo-maps get-style-descriptor --style Standard -- ~/.bashrc",
            "aws ec2 describe-instances --region us-east-1 -- out.json",
            // Operations whose outfile a value-less flag can hide.
            "aws geo-maps get-static-map --file-name m --crop-labels out.png",
            "aws iot-data get-thing-shadow --thing-name t out.json",
            "aws appconfig get-configuration --application a --environment e --configuration c --client-id x out",
            "aws cloudfront get-function --name f out",
            "aws location get-map-tile --map-name m --x 1 --y 1 --z 1 out",
            "aws medialive describe-input-device-thumbnail --input-device-id d --accept image/jpeg out.jpg",
        ] {
            assert_eq!(default_command_rule(&argv(command)), None, "{command}");
            assert!(read_only_check(&Value::String(command.into()), &mut || true).is_err(), "{command}");
        }
        for command in ["aws ec2 describe-instances --region us-east-1 --output json", "aws iam get-user --user-name u"] {
            assert!(default_command_rule(&argv(command)).is_some(), "{command}");
        }
    }

    #[test]
    fn read_only_runs_refuse_network_backed_defaults() {
        // Rules mode allows these reads, but they go over the network.
        for command in [
            "aws ec2 describe-instances --region us-east-1",
            "gh run list",
            "gh run view 123",
            "git status && gh run list",
            "ls | aws iam get-user --user-name u",
        ] {
            let message = read_only_check(&Value::String(command.into()), &mut || true).unwrap_err();
            assert!(message.contains("reaches the network"), "{command}: {message}");
        }
        assert!(default_command_rule(&argv("gh run list")).is_some());
        // Local inspection still runs.
        for command in ["git status", "ls -la | wc -l", "ps aux | grep cargo", "jq . a.json"] {
            assert_eq!(read_only_check(&Value::String(command.into()), &mut || true), Ok(()), "{command}");
        }
    }

    #[test]
    fn output_file_operands_keep_a_command_asking() {
        // `uniq in out` writes `out`; after `--` an output operand can look
        // like an option, so no `uniq` form is a default.
        for command in ["uniq", "uniq a.txt", "uniq -c a.txt", "uniq -- -x out", "uniq - out", "uniq a b"] {
            assert_eq!(default_command_rule(&argv(command)), None, "{command}");
            assert!(read_only_check(&Value::String(command.into()), &mut || true).is_err(), "{command}");
        }
        assert!(read_only_check(&Value::String("sort a | uniq -c".into()), &mut || true).is_err());
        // `sort` spills to the directory `-T` names; `-o` in any spelling writes.
        for command in [
            "sort -T /tmp/x a",
            "sort -nT/tmp/x a",
            "sort --temporary-directory=/tmp/x a",
            "sort --temp=/tmp/x a",
            "sort -o out a",
            "sort -- -o",
            "sort --out=f a",
        ] {
            assert_eq!(default_command_rule(&argv(command)), None, "{command}");
        }
        assert_eq!(default_command_rule(&argv("sort -n a")), Some("Bash(sort:*)"));
        // `sed -n` refuses a dash file operand, so `--` and `-` ask too.
        for command in ["sed -n 1p -- a", "sed -n 1p -", "sed -n 1p -i a"] {
            assert_eq!(default_command_rule(&argv(command)), None, "{command}");
        }
    }
}
