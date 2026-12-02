//! The names the living-docs drift check treats as real: every agent tool the
//! MCP server offers and every `mast` subcommand. The engine cannot see
//! either, so the binary hands them over before the engine starts.

use std::collections::BTreeSet;
use std::sync::Arc;

use clap::CommandFactory;
use mast_engine::living_docs::KnownSymbols;
use mast_mcp::{Mast, Tools};

use crate::Cli;

/// `daemon`, `daemon install`, ... for every command, hidden ones included.
fn subcommand_paths(command: &clap::Command, prefix: &str, out: &mut BTreeSet<String>) {
    for sub in command.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let path = if prefix.is_empty() {
            sub.get_name().to_owned()
        } else {
            format!("{prefix} {}", sub.get_name())
        };
        out.insert(path.clone());
        subcommand_paths(sub, &path, out);
    }
}

/// The catalog an agent with a token sees; the connection is never used.
fn tool_names() -> BTreeSet<String> {
    let mast = Mast::new(String::new(), Some(String::new()));
    Tools::new(Arc::new(mast))
        .list()
        .into_iter()
        .map(|tool| tool.name.to_owned())
        .collect()
}

pub fn known_symbols() -> KnownSymbols {
    let mut cli_subcommands = BTreeSet::new();
    subcommand_paths(&Cli::command(), "", &mut cli_subcommands);
    KnownSymbols {
        tool_names: tool_names(),
        cli_subcommands,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_sets_hold_real_names() {
        let known = known_symbols();
        assert!(known.tool_names.contains("whoami"));
        assert!(known.tool_names.contains("living_doc_register"));
        assert!(known.cli_subcommands.contains("daemon"));
        assert!(known.cli_subcommands.contains("daemon install"));
        assert!(known.cli_subcommands.contains("build-job-supervise"));
    }
}
