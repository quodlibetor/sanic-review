//! Checks every GraphQL document sent against GitHub's published schema,
//! offline, so a field or argument GitHub doesn't have fails a test rather
//! than every poll. The schema is vendored in `schema/`; its README says
//! how to refresh it.

use std::path::{Path, PathBuf};

use apollo_compiler::{
    ExecutableDocument, Schema,
    executable::{Selection, SelectionSet},
    validation::Valid,
};

use crate::graphql::{
    MAX_BRIEFS, MAX_PRS, MAX_SUMMARIES, QUERIES, brief_batch_query, pr_batch_query,
    summary_batch_query,
};

fn schema() -> Valid<Schema> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("schema/github.graphql");
    let sdl = std::fs::read_to_string(&path).unwrap();
    // GitHub's SDL has quirks a strict schema validation objects to; the
    // queries are what's under test.
    let schema = Schema::parse(sdl, &path).unwrap_or_else(|with_errors| with_errors.partial);
    Valid::assume_valid(schema)
}

#[test]
fn every_query_matches_githubs_schema() {
    let schema = schema();
    for (name, query) in QUERIES {
        if let Err(errors) = ExecutableDocument::parse_and_validate(&schema, *query, *name) {
            panic!("{name} doesn't match GitHub's schema:\n{}", errors.errors);
        }
    }
}

#[test]
fn the_brief_batches_match_githubs_schema() {
    let schema = schema();
    for count in [1, 2, MAX_BRIEFS] {
        let query = brief_batch_query(count);
        if let Err(errors) = ExecutableDocument::parse_and_validate(&schema, query, "brief batch") {
            panic!(
                "a batch of {count} briefs doesn't match GitHub's schema:\n{}",
                errors.errors
            );
        }
    }
}

#[test]
fn the_pr_batches_match_githubs_schema() {
    let schema = schema();
    for count in [1, 2, MAX_PRS] {
        let query = pr_batch_query(count);
        if let Err(errors) = ExecutableDocument::parse_and_validate(&schema, query, "PR batch") {
            panic!(
                "a batch of {count} PRs doesn't match GitHub's schema:\n{}",
                errors.errors
            );
        }
    }
}

#[test]
fn the_summary_batches_match_githubs_schema() {
    let schema = schema();
    for count in [1, 2, MAX_SUMMARIES] {
        let query = summary_batch_query(count);
        if let Err(errors) = ExecutableDocument::parse_and_validate(&schema, query, "summary batch")
        {
            panic!(
                "a batch of {count} summaries doesn't match GitHub's schema:\n{}",
                errors.errors
            );
        }
    }
}

/// The most nodes GitHub lets one request ask for.
const NODE_LIMIT: u64 = 500_000;

/// The nodes `set` could ask GitHub for at worst, as GitHub counts them
/// against its limit: each connection's `first` or `last` times those of
/// the connections it's under, `outer`.
fn worst_nodes(doc: &ExecutableDocument, set: &SelectionSet, outer: u64) -> u64 {
    set.selections
        .iter()
        .map(|selection| match selection {
            Selection::Field(field) => {
                let page = field
                    .arguments
                    .iter()
                    .filter(|a| a.name == "first" || a.name == "last")
                    .find_map(|a| a.value.to_i32())
                    .map(|n| u64::try_from(n).unwrap());
                match page {
                    Some(n) => outer * n + worst_nodes(doc, &field.selection_set, outer * n),
                    None => worst_nodes(doc, &field.selection_set, outer),
                }
            }
            Selection::FragmentSpread(spread) => worst_nodes(
                doc,
                &doc.fragments[&spread.fragment_name].selection_set,
                outer,
            ),
            Selection::InlineFragment(inline) => worst_nodes(doc, &inline.selection_set, outer),
        })
        .sum()
}

#[test]
fn a_full_batch_stays_under_githubs_node_limit() {
    let schema = schema();
    for (what, query) in [
        ("summaries", summary_batch_query(MAX_SUMMARIES)),
        ("full snapshots", pr_batch_query(MAX_PRS)),
    ] {
        let doc = ExecutableDocument::parse_and_validate(&schema, query, what).unwrap();
        let nodes: u64 = doc
            .operations
            .iter()
            .map(|op| worst_nodes(&doc, &op.selection_set, 1))
            .sum();
        assert!(
            nodes < NODE_LIMIT,
            "a full batch of {what} could ask for {nodes} nodes; GitHub allows {NODE_LIMIT}"
        );
        // The count is real: one PR alone asks for thousands.
        assert!(nodes > 1_000, "{what}: {nodes}");
    }
}

/// Queries are string constants named `*_QUERY` or `*_MUTATION`, and each
/// is listed in `QUERIES`; no document is written inline at a call site.
#[test]
fn every_query_is_listed() {
    for path in sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src")) {
        let text = std::fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let line = line.trim();
            let line = line.strip_prefix("pub(crate) ").unwrap_or(line);
            let line = line.strip_prefix("pub(super) ").unwrap_or(line);
            let line = line.strip_prefix("pub ").unwrap_or(line);
            if let Some(rest) = line.strip_prefix("const ")
                && let Some((name, _)) = rest.split_once(':')
                && (name.ends_with("_QUERY") || name.ends_with("_MUTATION"))
            {
                assert!(
                    QUERIES.iter().any(|(listed, _)| *listed == name),
                    "{name} in {} isn't in `QUERIES`",
                    path.display()
                );
            }
        }
        // This file names the calls in string literals itself.
        if path.ends_with("schema_check.rs") {
            continue;
        }
        // rustfmt puts the query argument on its own line once a call
        // wraps, so look past the newline.
        for call in [".graphql(", ".graphql_raw("] {
            for (at, _) in text.match_indices(call) {
                let arg = text[at + call.len()..].trim_start();
                assert!(
                    !arg.starts_with('"') && !arg.starts_with("r\"") && !arg.starts_with("r#"),
                    "a GraphQL document written inline in {}: make it a `*_QUERY` const",
                    path.display()
                );
            }
        }
    }
}

/// Every file under `dir`, its subdirectories' included.
fn sources(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(sources(&path));
        } else {
            files.push(path);
        }
    }
    files
}
