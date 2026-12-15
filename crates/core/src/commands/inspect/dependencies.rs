//! Print the module dependency graph of the workspace, as a listing or as JSON.

use clap::{Arg, ArgAction, ArgMatches};

use crate::context::Context;
use crate::diagnostics::Diagnostics;
use crate::graph::{self, Graph};
use crate::output;
use crate::registry::Registration;
use crate::termination::Termination;

pub(crate) const REGISTRATION: Registration = Registration::Command {
    args,
    run,
    hidden: false,
};

const EMPTY: &str = "no modules with a winter-ext.toml found";

fn args(command: clap::Command) -> clap::Command {
    command
        .about("Print the module dependency graph of the workspace")
        .arg(
            Arg::new("json")
                .long("json")
                .action(ArgAction::SetTrue)
                .help(
                    "Print the graph as one JSON object of each module to the modules it requires",
                ),
        )
}

fn run(matches: &ArgMatches, cx: &mut Context<'_>) -> Termination {
    let json = matches.get_flag("json");
    let mut diagnostics = Diagnostics {
        err: &mut *cx.err,
        log: cx.log,
    };
    let graph = match graph::inspect(cx.files, cx.cwd, &mut diagnostics) {
        Ok(graph) => graph,
        Err(error) => return Termination::Config(Box::new(error)),
    };
    if json {
        output::document(cx.out, &document(&graph))
    } else if graph.nodes.is_empty() {
        output::line(cx.out, EMPTY)
    } else {
        output::text(cx.out, &listing(&graph))
    }
}

/// One `<name> → <requires>` line per node, `—` for a node that requires nothing.
fn listing(graph: &Graph) -> String {
    graph
        .nodes
        .iter()
        .map(|node| {
            let requires = if node.requires.is_empty() {
                "—".to_owned()
            } else {
                node.requires.join(", ")
            };
            format!("{} → {requires}\n", node.name)
        })
        .collect()
}

/// The object of each module name to the array of the names it requires.
fn document(graph: &Graph) -> serde_json::Value {
    graph
        .adjacency()
        .into_iter()
        .map(|(name, requires)| (name.to_owned(), serde_json::json!(requires)))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::ModuleNode;

    fn node(name: &str, requires: &[&str]) -> ModuleNode {
        ModuleNode {
            name: name.to_owned(),
            requires: requires.iter().map(|r| (*r).to_owned()).collect(),
        }
    }

    fn graph() -> Graph {
        Graph {
            nodes: vec![node("a", &[]), node("b", &["a", "zz"])],
            skipped: vec![],
        }
    }

    #[test]
    fn the_listing_has_one_line_per_node() {
        args(clap::Command::new("dependencies")).debug_assert();
        assert_eq!(listing(&graph()), "a → —\nb → a, zz\n");
    }

    #[test]
    fn the_document_maps_each_node_to_its_requires() {
        assert_eq!(document(&graph()).to_string(), r#"{"a":[],"b":["a","zz"]}"#);
    }
}
