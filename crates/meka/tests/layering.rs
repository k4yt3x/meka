//! The dependency direction of the tree, as a test.
//!
//! Every top-level module has a rank in [`RANKS`], and a `crate::<module>` path in production code
//! is an edge that may only point at a module of strictly greater rank: further down the tree.
//! Siblings may not name each other, so the tree is a DAG by construction rather than by a list of
//! forbidden pairs, and a module added without a rank fails the test until it is placed. Between
//! the workspace's crates the compiler decides, since a crate cannot name one above it, so the
//! edges read are each crate's own.
//!
//! Test code is stripped before edges are read: a `#[cfg(test)]` module or item may reach anywhere,
//! because it ships nowhere, and so may a fixture the `testing` feature opens to the tests of the
//! crates above. Doc comments are ignored for the same reason.
//!
//! Edges that exist and are scheduled to go are listed in [`TOLERATED`], so the test fails in
//! both directions: a new upward or sideways edge fails, and removing a tolerated one without
//! deleting its entry fails too, which keeps the list an honest ledger of what is left.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "tests panic on failure by design, and indexing a JSON document is the readable form"
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

/// Every top-level module and its rank, grouped by the crate that holds it. Lower is higher in the
/// tree: inside one crate an edge must point from a lower number to a strictly greater one. Between
/// two crates the numbers decide nothing, since the compiler does.
const RANKS: &[(&str, u32)] = &[
    // The binary.
    ("main", 0),
    // The one-shot and the clap handlers, side by side, as every host is beside `cli`: a slash
    // command and its subcommand each run their own handler and draw with the same functions of
    // `render`, so neither names the other.
    ("oneshot", 1),
    ("cli", 1),
    // `meka-http`. `meka serve`, a host beside the others.
    ("http", 1),
    // `meka-acp`. `meka acp`, a host beside the others.
    ("acp", 1),
    // `meka-tui`. The screen, a host beside the others.
    ("tui", 1),
    // `meka-host`: what the hosts share, and beside its root the presentation, reached only from
    // the layers that own a terminal; `render` draws what the runtime answers them, so it sits
    // above the runtime.
    ("host", 1),
    ("relay", 2),
    ("render", 3),
    // `meka-runtime`. The layer that owns sessions, between the hosts and the agent.
    ("runtime", 4),
    // The installation's editor: the doors both surfaces write `config.toml` and the credential
    // rows through, below them so neither prompts nor bodies reach it, and below the runtime,
    // which serves the file after each write.
    ("installation", 5),
    // The JSON shapes both hosts print, converted from the domain types below them.
    ("view", 6),
    // The scheduler runs schedules; `schedule`, in the base, is what a schedule is.
    ("scheduler", 9),
    // `meka-agent`. The system prompt reads the scheduled and background state it describes.
    ("agent", 5),
    ("prompt", 7),
    // `meka-tools`. A session's materials hold the background handles.
    ("tools", 6),
    ("session", 8),
    ("background", 9),
    // `meka-mcp` and `meka-provider`, side by side.
    ("mcp", 10),
    ("provider", 11),
    // `meka-store`.
    ("store", 12),
    // `meka-base`.
    ("ports", 13),
    ("skills", 13),
    ("instructions", 13),
    ("sandbox", 13),
    ("workspace", 14),
    ("tokens", 14),
    ("schedule", 15),
    ("oauth", 15),
    // Records the store keeps, defined below it: turns, inbox items, background tasks.
    ("turn", 15),
    ("inbox", 15),
    ("task", 15),
    // The model: vocabulary every layer above may hold.
    ("conversation", 16),
    ("config", 16),
    ("memory", 16),
    // What a reply spent, which the conversation records beside each reply.
    ("stats", 17),
    ("entry", 17),
    ("permission", 17),
    ("checklist", 17),
    // The redaction a stat counts.
    ("image", 18),
    // Leaves. `process` is the one door for every process Meka starts, below `sandbox`, which
    // takes its job definition from it.
    ("fs", 18),
    ("process", 18),
    ("error", 19),
    ("sync", 19),
    ("clock", 19),
    ("text", 20),
    ("streams", 19),
    ("paths", 19),
];

/// Edges that exist and are scheduled to go. Each is one file's use of a module at or above
/// its own rank.
const TOLERATED: &[(&str, &str)] = &[];

/// For each library crate whose root is a ranked module (`store.rs` is the root of `meka-store`),
/// the ranked modules it holds beside that root. Every other file of the crate is the root's
/// module, whatever it is named: the store's own `schedule.rs` is the store's, not the base's
/// `schedule`, and only this table can say so. A library with a ranked root that is missing here
/// fails the test, and so does a module listed here that its crate does not hold.
const BESIDE_THE_ROOT: &[(&str, &[&str])] = &[
    ("store", &[]),
    ("provider", &[]),
    ("mcp", &[]),
    ("tools", &["session", "background"]),
    ("agent", &["prompt"]),
    ("runtime", &["installation", "scheduler", "view"]),
    ("host", &["relay", "render"]),
    ("http", &[]),
    ("acp", &[]),
    ("tui", &[]),
];

/// The attributes that mark test code: `#[cfg(test)]`, and the gate of a fixture another crate's
/// tests borrow, whose feature only a dev-dependency turns on.
const TEST_GATES: &[&str] = &["#[cfg(test)]", "#[cfg(any(test, feature = \"testing\"))]"];

/// The workspace's root, which every path in a ledger here is from: two directories above the
/// binary's crate, whose test this is.
fn workspace_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("the binary's crate sits two directories below the workspace's root")
}

/// Every directory of Rust source in the workspace: each member's `crates/<name>/src/`, the
/// binary's among them.
fn source_directories(root: &Path) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let members = fs::read_dir(root.join("crates")).expect("read the members' directory");
    for member in members {
        let source = member.expect("read a directory entry").path().join("src");
        if source.is_dir() {
            directories.push(source);
        }
    }
    directories.sort();
    directories
}

/// The root file of the crate whose sources are `directory`, and whether the crate is a library:
/// the `[lib] path` its manifest names, or the binary's `main.rs`.
fn crate_root(directory: &Path) -> (PathBuf, bool) {
    let crate_directory = directory
        .parent()
        .expect("a source directory sits in its crate's");
    let manifest: toml::Table = fs::read_to_string(crate_directory.join("Cargo.toml"))
        .expect("read a crate's manifest")
        .parse()
        .expect("a crate's manifest parses");
    match manifest
        .get("lib")
        .and_then(|lib| lib.get("path"))
        .and_then(toml::Value::as_str)
    {
        Some(path) => (crate_directory.join(path), true),
        None => (directory.join("main.rs"), false),
    }
}

/// Every production `.rs` file of every crate, sorted.
fn workspace_production_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for directory in source_directories(root) {
        production_files(&directory, &mut files);
    }
    files.sort();
    files
}

fn source_files(directory: &Path, into: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(directory).expect("read a source directory");
    for entry in entries {
        let path = entry.expect("read a directory entry").path();
        if path.is_dir() {
            source_files(&path, into);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            into.push(path);
        }
    }
}

/// Every `.rs` file under `directory` that holds production code: all of them but the test modules.
fn production_files(directory: &Path, into: &mut Vec<PathBuf>) {
    let mut all = Vec::new();
    source_files(directory, &mut all);
    into.extend(all.into_iter().filter(|path| !is_test_module(path)));
}

/// Whether `path` is a module its parent declares under `#[cfg(test)]`, as `src/a/b/tests.rs` is
/// for an `src/a/b.rs` that holds `#[cfg(test)] mod tests;`. Such a file is test code from its
/// first line to its last and carries no attribute of its own to say so. Asked of the declaration
/// rather than of the file's name: a product file called `tests.rs` is read as product code.
fn is_test_module(path: &Path) -> bool {
    let (Some(name), Some(directory)) = (
        path.file_stem().and_then(|stem| stem.to_str()),
        path.parent(),
    ) else {
        return false;
    };
    // `src/a/b/tests.rs` is declared by `src/a/b.rs`, and a file directly in a crate's `src/` by
    // the crate's root: `src/tests.rs` by `src/main.rs`, a library's by its `[lib] path`.
    let beside = directory.with_extension("rs");
    let parent = if beside.is_file() {
        beside
    } else if directory.file_name().is_some_and(|name| name == "src") {
        crate_root(directory).0
    } else {
        return false;
    };
    fs::read_to_string(parent).is_ok_and(|source| declares_test_module(&source, name))
}

/// Whether `source` declares `mod <name>;` once, and under one of the [`TEST_GATES`], with or
/// without further attributes and a doc comment between the two.
///
/// Read line by line, each line whole: an attribute quoted inside a comment declares nothing. A
/// module declared twice is product code, since the second declaration is the build's own file
/// behind `#[cfg(not(test))]`; erring that way is the safe direction, because test code read as
/// product code fails a ledger loudly and product code read as test code is never read at all.
fn declares_test_module(source: &str, name: &str) -> bool {
    let declaration = format!("mod {name};");
    let lines: Vec<&str> = source.lines().map(str::trim).collect();
    let mut declared = lines.iter().enumerate().filter(|(_, line)| {
        let line = ["pub(crate) ", "pub(super) ", "pub "]
            .iter()
            .find_map(|visibility| line.strip_prefix(visibility))
            .unwrap_or(line);
        line == declaration
    });
    let (Some((at, _)), None) = (declared.next(), declared.next()) else {
        return false;
    };
    lines[..at]
        .iter()
        .rev()
        .take_while(|line| line.starts_with("#[") || line.starts_with("///"))
        .any(|line| TEST_GATES.contains(line))
}

/// The source with whatever stands under one of the [`TEST_GATES`] removed: an item (a module, a
/// function, an `impl` block, a `use`) or a part of one (a field, a match arm, a statement), each
/// to where [`skip_item`] says it ends.
fn strip_test_code(source: &str) -> String {
    let mut kept = String::with_capacity(source.len());
    let mut rest = source;
    while let Some((at, gate)) = TEST_GATES
        .iter()
        .filter_map(|gate| rest.find(gate).map(|at| (at, *gate)))
        .min()
    {
        kept.push_str(&rest[..at]);
        let after_attribute = &rest[at + gate.len()..];
        let after_item = skip_item(after_attribute);
        // The item's lines stay as blank lines, so a line counted in what is kept is the line
        // in the file.
        let skipped = &rest[at..rest.len() - after_item.len()];
        kept.push_str(&"\n".repeat(skipped.matches('\n').count()));
        rest = after_item;
    }
    kept.push_str(rest);
    kept
}

/// What follows whatever an attribute is on. An item ends at its closing brace, or at its `;` when
/// it has no body; anything else (a field, a variant, an argument, a match arm, a statement) ends
/// where [`element_end`] says. Further attributes on the same thing are part of it.
fn skip_item(text: &str) -> &str {
    let mut rest = text;
    loop {
        let trimmed = rest.trim_start();
        if trimmed.starts_with("#[") {
            let close = trimmed.find(']').expect("an attribute closes");
            rest = &trimmed[close + 1..];
            continue;
        }
        rest = trimmed;
        break;
    }
    if !opens_an_item(rest) {
        return &rest[element_end(rest)..];
    }
    match item_end(rest) {
        Some((end, ';')) => &rest[end + 1..],
        Some((open, _)) => {
            let (_, after) = split_group(&rest[open + 1..]);
            after
        }
        None => "",
    }
}

/// The words an item opens with, after its visibility.
const ITEM_KEYWORDS: &[&str] = &[
    "mod",
    "fn",
    "async",
    "const",
    "static",
    "struct",
    "enum",
    "union",
    "trait",
    "impl",
    "unsafe",
    "extern",
    "use",
    "type",
    "macro_rules",
];

/// Whether `text` opens an item rather than a part of one: a field named `publisher` or
/// `type_name` opens none, so a keyword counts only as a whole word.
fn opens_an_item(text: &str) -> bool {
    let whole_word = |text: &str, word: &str| {
        text.strip_prefix(word).is_some_and(|after| {
            !after
                .chars()
                .next()
                .is_some_and(|next| next.is_alphanumeric() || next == '_')
        })
    };
    let after_visibility = if whole_word(text, "pub") {
        let after = text["pub".len()..].trim_start();
        match after.strip_prefix('(') {
            Some(scope) => scope
                .split_once(')')
                .map_or(after, |(_, rest)| rest.trim_start()),
            None => after,
        }
    } else {
        text
    };
    ITEM_KEYWORDS
        .iter()
        .any(|keyword| whole_word(after_visibility, keyword))
}

/// Where a part of an item ends, as an offset into `text`: after the `,` or `;` that closes it,
/// after the block it ends with, or at the close of the group that holds it, whichever comes first
/// outside its own groups.
///
/// An attribute on a field, a variant, an argument, a match arm or a statement covers that part
/// alone. Read as an item it would run to the next brace group, and take whatever product code
/// stands between out of every ledger's sight. A comma between generic arguments ends nothing, so
/// angle brackets are counted where they open after a name or a path.
fn element_end(text: &str) -> usize {
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let mut depth = 0_usize;
    let mut angles = 0_usize;
    let mut index = 0;
    while index < characters.len() {
        let (offset, character) = characters[index];
        let next = characters.get(index + 1).map(|(_, next)| *next);
        let previous = index.checked_sub(1).map(|before| characters[before].1);
        match character {
            '/' if next == Some('/') => {
                while index < characters.len() && characters[index].1 != '\n' {
                    index += 1;
                }
            }
            '/' if next == Some('*') => {
                index += 2;
                while index + 1 < characters.len()
                    && !(characters[index].1 == '*' && characters[index + 1].1 == '/')
                {
                    index += 1;
                }
                index += 2;
            }
            '"' => index = skip_string(&characters, index),
            'r' if matches!(next, Some('"') | Some('#'))
                && raw_string_starts(&characters, index) =>
            {
                index = skip_raw_string(&characters, index);
            }
            '\'' => index = skip_char_literal(&characters, index),
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' if depth == 0 => return offset,
            ')' | ']' => depth -= 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let after = offset + 1;
                    let following = text[after..].trim_start();
                    if following.starts_with([',', ';']) {
                        return text.len() - following.len() + 1;
                    }
                    if !continues_after_a_block(following) {
                        return after;
                    }
                }
            }
            '<' if previous.is_some_and(|before| {
                before.is_alphanumeric() || before == '_' || before == ':'
            }) =>
            {
                angles += 1;
            }
            '>' if angles > 0 && !matches!(previous, Some('-' | '=')) => angles -= 1,
            ',' | ';' if depth == 0 && angles == 0 => return offset + 1,
            _ => {}
        }
        index += 1;
    }
    text.len()
}

/// Whether what follows a block still belongs to the part the block is in: a match arm's `=>`, its
/// guard or its next pattern after a pattern in braces, an `else`, a method call, a `?`, an
/// assignment or a cast.
fn continues_after_a_block(following: &str) -> bool {
    ["=", ".", "?", "|"]
        .iter()
        .any(|token| following.starts_with(token))
        || ["else", "if", "as"].iter().any(|word| {
            following.strip_prefix(word).is_some_and(|after| {
                !after
                    .chars()
                    .next()
                    .is_some_and(|next| next.is_alphanumeric() || next == '_')
            })
        })
}

/// Where an item's head ends: its first `{` or `;`, whichever comes first, and which it is.
///
/// One inside a string, a char literal or a comment does not count. A test-only constant whose text
/// holds a brace would otherwise read as an item with a body, and the scan for that body's close
/// would take product code that follows it out of every ledger's sight.
fn item_end(text: &str) -> Option<(usize, char)> {
    let characters: Vec<(usize, char)> = text.char_indices().collect();
    let mut index = 0;
    while index < characters.len() {
        let (offset, character) = characters[index];
        let next = characters.get(index + 1).map(|(_, next)| *next);
        match character {
            '/' if next == Some('/') => {
                while index < characters.len() && characters[index].1 != '\n' {
                    index += 1;
                }
            }
            '/' if next == Some('*') => {
                index += 2;
                while index + 1 < characters.len()
                    && !(characters[index].1 == '*' && characters[index + 1].1 == '/')
                {
                    index += 1;
                }
                index += 2;
            }
            '"' => index = skip_string(&characters, index),
            'r' if matches!(next, Some('"') | Some('#'))
                && raw_string_starts(&characters, index) =>
            {
                index = skip_raw_string(&characters, index);
            }
            '\'' => index = skip_char_literal(&characters, index),
            '{' | ';' => return Some((offset, character)),
            _ => {}
        }
        index += 1;
    }
    None
}

/// The `crate::<module>` edges in one file, ignoring comment lines so a doc link is not an edge.
///
/// A grouped import, `use crate::{agent::Agent, store::Store}`, names one module per top-level
/// entry, so the group is opened and each entry's first segment counts. Without that a file could
/// reach up the tree through a group and never be seen doing it.
fn edges_of(source: &str) -> BTreeSet<String> {
    let code = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut edges = BTreeSet::new();
    let mut rest = code.as_str();
    while let Some(at) = rest.find("crate::") {
        rest = &rest[at + "crate::".len()..];
        if let Some(group) = rest.strip_prefix('{') {
            let (inner, after) = split_group(group);
            for entry in top_level_entries(inner) {
                if let Some(module) = leading_module(entry) {
                    edges.insert(module);
                }
            }
            rest = after;
        } else if let Some(module) = leading_module(rest) {
            edges.insert(module);
        }
    }
    edges
}

/// The text inside a brace group that has just been opened, and what follows its close.
///
/// A brace inside a string, a char literal or a comment does not count: a test that scans source
/// text may hold `"\n    }\n"`, and a comment may mention `{` alone.
fn split_group(after_open: &str) -> (&str, &str) {
    let characters: Vec<(usize, char)> = after_open.char_indices().collect();
    let mut depth = 1;
    let mut index = 0;
    while index < characters.len() {
        let (offset, character) = characters[index];
        let next = characters.get(index + 1).map(|(_, next)| *next);
        match character {
            '/' if next == Some('/') => {
                while index < characters.len() && characters[index].1 != '\n' {
                    index += 1;
                }
            }
            '/' if next == Some('*') => {
                index += 2;
                while index + 1 < characters.len()
                    && !(characters[index].1 == '*' && characters[index + 1].1 == '/')
                {
                    index += 1;
                }
                index += 2;
            }
            '"' => index = skip_string(&characters, index),
            'r' if matches!(next, Some('"') | Some('#'))
                && raw_string_starts(&characters, index) =>
            {
                index = skip_raw_string(&characters, index);
            }
            '\'' => index = skip_char_literal(&characters, index),
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return (&after_open[..offset], &after_open[offset + 1..]);
                }
            }
            _ => {}
        }
        index += 1;
    }
    (after_open, "")
}

/// The index of the closing quote of the string that opens at `start`, honoring escapes.
fn skip_string(characters: &[(usize, char)], start: usize) -> usize {
    let mut index = start + 1;
    while index < characters.len() {
        match characters[index].1 {
            '\\' => index += 2,
            '"' => return index,
            _ => index += 1,
        }
    }
    characters.len()
}

/// Whether `r` at `start` opens a raw string (`r"` or `r#"`), not an identifier.
fn raw_string_starts(characters: &[(usize, char)], start: usize) -> bool {
    let preceded_by_identifier =
        start > 0 && (characters[start - 1].1.is_alphanumeric() || characters[start - 1].1 == '_');
    if preceded_by_identifier {
        return false;
    }
    let mut index = start + 1;
    while index < characters.len() && characters[index].1 == '#' {
        index += 1;
    }
    index < characters.len() && characters[index].1 == '"'
}

/// The index of the last character of the raw string that opens at `start`.
fn skip_raw_string(characters: &[(usize, char)], start: usize) -> usize {
    let mut hashes = 0;
    let mut index = start + 1;
    while characters[index].1 == '#' {
        hashes += 1;
        index += 1;
    }
    index += 1;
    while index < characters.len() {
        if characters[index].1 == '"'
            && (1..=hashes)
                .all(|offset| characters.get(index + offset).map(|(_, c)| *c) == Some('#'))
        {
            return index + hashes;
        }
        index += 1;
    }
    characters.len()
}

/// The index of the closing quote of a char literal at `start`, or `start` itself for a lifetime.
fn skip_char_literal(characters: &[(usize, char)], start: usize) -> usize {
    match (
        characters.get(start + 1).map(|(_, c)| *c),
        characters.get(start + 2).map(|(_, c)| *c),
    ) {
        (Some('\\'), _) => {
            let mut index = start + 2;
            while index < characters.len() && characters[index].1 != '\'' {
                index += 1;
            }
            index
        }
        (Some(_), Some('\'')) => start + 2,
        _ => start,
    }
}

/// The comma-separated entries of a group, ignoring commas inside nested groups.
fn top_level_entries(inner: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut depth = 0;
    let mut start = 0;
    for (index, character) in inner.char_indices() {
        match character {
            '{' => depth += 1,
            '}' => depth -= 1,
            ',' if depth == 0 => {
                entries.push(inner[start..index].trim());
                start = index + 1;
            }
            _ => {}
        }
    }
    entries.push(inner[start..].trim());
    entries
}

/// The module an entry or path starts with: its first identifier, if it is one. An item defined
/// at the crate root reads as a module too, and has no rank, so a path to one is reported rather
/// than passed over.
fn leading_module(text: &str) -> Option<String> {
    let module: String = text
        .trim_start()
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
        .collect();
    (!module.is_empty()).then_some(module)
}

/// The module a production file belongs to, from its path inside its crate's `src/` (`inside`),
/// the stem of the crate's root file, whether the crate is a library, and the modules
/// [`BESIDE_THE_ROOT`] lists for it (`None` for a crate whose root is not a ranked module). In the
/// binary and in a library whose root only declares modules, the first component names it:
/// `crates/meka/src/cli/session.rs` belongs to `cli`, `crates/meka-base/src/config/profile.rs` to
/// `config`, and a crate's root file is its `main`. A library whose root is a ranked module is that
/// module throughout, but for a module the table lists beside it.
fn top_module<'a>(
    inside: &'a str,
    root: &'a str,
    library: bool,
    beside: Option<&[&str]>,
) -> &'a str {
    let first = inside.split('/').next().expect("a non-empty path");
    let module = first.strip_suffix(".rs").unwrap_or(first);
    match beside {
        Some(beside) if beside.contains(&module) => module,
        Some(_) => root,
        None if library && module == root => "main",
        None => module,
    }
}

#[test]
fn no_module_reaches_a_layer_above_or_beside_it() {
    let root = workspace_root();
    let ranks: BTreeMap<&str, u32> = RANKS.iter().copied().collect();
    // Each production file with its module, and the module its crate's root is when the crate is
    // a library whose root is a ranked module, where an unranked `crate::<name>` is that module's.
    let tables: BTreeMap<&str, &[&str]> = BESIDE_THE_ROOT.iter().copied().collect();
    let mut violations = Vec::new();
    let mut tabled = BTreeSet::new();
    let mut files = Vec::new();
    for directory in source_directories(root) {
        let (crate_root, library) = crate_root(&directory);
        let root_module = crate_root
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("a crate root's name")
            .to_string();
        let ranked_root = library && ranks.contains_key(root_module.as_str());
        let beside = if ranked_root {
            let Some(&beside) = tables.get(root_module.as_str()) else {
                violations.push(format!(
                    "the library rooted at `{root_module}` is not in BESIDE_THE_ROOT; place it"
                ));
                continue;
            };
            tabled.insert(root_module.clone());
            for module in beside {
                let held = directory.join(format!("{module}.rs")).is_file();
                if !held {
                    violations.push(format!(
                        "BESIDE_THE_ROOT lists `{module}` beside `{root_module}`, which does not hold it"
                    ));
                }
            }
            Some(beside)
        } else {
            None
        };
        let owner = ranked_root.then(|| (root_module.clone(), beside.unwrap_or_default()));
        let mut crate_files = Vec::new();
        production_files(&directory, &mut crate_files);
        for path in crate_files {
            let inside = path
                .strip_prefix(&directory)
                .expect("a path under its crate's src/")
                .to_string_lossy()
                .replace('\\', "/");
            let module = top_module(&inside, &root_module, library, beside).to_string();
            files.push((path, module, owner.clone()));
        }
    }
    for (module, _) in BESIDE_THE_ROOT {
        if !tabled.contains(*module) {
            violations.push(format!(
                "BESIDE_THE_ROOT lists `{module}`, which roots no library; remove it"
            ));
        }
    }
    files.sort();
    // Every ranked module is some file's: a ranked module that sits in a library crate beside its
    // root and is missing from that crate's table reads as the root's, and is caught here.
    let placed: BTreeSet<&str> = files.iter().map(|(_, module, _)| module.as_str()).collect();
    for (module, _) in RANKS {
        if !placed.contains(module) {
            violations.push(format!(
                "ranked module `{module}` is no production file's; a library's table may miss it"
            ));
        }
    }

    let allowed: BTreeSet<(&str, &str)> = TOLERATED.iter().copied().collect();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();

    for (path, module, owner) in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).expect("read a source file");
        let module = module.as_str();
        let Some(&rank) = ranks.get(module) else {
            violations.push(format!(
                "{relative}: module `{module}` has no rank; place it"
            ));
            continue;
        };
        for edge in edges_of(&strip_test_code(&source)) {
            // In a library whose root is a ranked module, `crate::<name>` is the root's own unless
            // the name is a module the table lists beside it.
            let edge = match owner {
                Some((owner, beside)) if !beside.contains(&edge.as_str()) => owner.clone(),
                _ => edge,
            };
            if edge == module {
                continue;
            }
            let Some(&target_rank) = ranks.get(edge.as_str()) else {
                // A module added without a rank, or an item defined at the root: `main` is rank
                // 0, so nothing below it may name what it defines.
                violations.push(format!("{relative} names crate::{edge}, which has no rank"));
                continue;
            };
            if target_rank > rank {
                continue;
            }
            if allowed.contains(&(relative.as_str(), edge.as_str())) {
                seen.insert((relative.clone(), edge));
                continue;
            }
            let direction = if target_rank == rank {
                "beside"
            } else {
                "above"
            };
            violations.push(format!(
                "{relative} names crate::{edge}, which is {direction} it"
            ));
        }
    }

    for (file, module) in TOLERATED {
        if !seen.contains(&((*file).to_string(), (*module).to_string())) {
            violations.push(format!(
                "{file} does not name crate::{module}; remove it from the tolerated list"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "layering violations:\n  {}",
        violations.join("\n  ")
    );
}

/// Files whose production code may name the process's temp directory, and why. An honest ledger
/// like [`TOLERATED`]: an entry that stops being true fails the test too.
const TEMP_DIRECTORY_USERS: &[(&str, &str)] = &[
    (
        "crates/meka/src/cli/memory.rs",
        "`meka memory edit` hands the body to `$EDITOR` through a file, at the user's command",
    ),
    (
        "crates/meka-store/src/store.rs",
        "an in-memory store, which only tests open, needs a lock directory somewhere",
    ),
];

/// Below `unrestricted`, the Meka process writes to its store and nothing else. Production code
/// names the temp directory only where [`TEMP_DIRECTORY_USERS`] says, and the platform cache
/// directory nowhere. A new use of either is a new door out of the store, and has to be argued for
/// in the ledger rather than slipped in as a fallback.
#[test]
fn production_code_names_the_temp_directory_only_where_the_ledger_says() {
    let root = workspace_root();
    let files = workspace_production_files(root);

    let allowed: BTreeSet<&str> = TEMP_DIRECTORY_USERS.iter().map(|(file, _)| *file).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).expect("read a source file");
        let code = strip_test_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        if code.contains("cache_dir()") {
            violations.push(format!("{relative} names the platform cache directory"));
        }
        if code.contains("temp_dir()") {
            if allowed.contains(relative.as_str()) {
                seen.insert(relative);
            } else {
                violations.push(format!("{relative} names the temp directory"));
            }
        }
    }

    for (file, _) in TEMP_DIRECTORY_USERS {
        if !seen.contains(*file) {
            violations.push(format!(
                "{file} no longer names the temp directory; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "writes outside the store:\n  {}",
        violations.join("\n  ")
    );
}

/// Files whose production code may read a `MEKA_*` environment variable, and why. The same kind
/// of ledger as [`TEMP_DIRECTORY_USERS`]: an entry that stops being true fails the test too.
const ENVIRONMENT_READERS: &[(&str, &str)] = &[
    (
        "crates/meka-base/src/config.rs",
        "`Environment::from_process` reads the operational variables, once, for `main` to hand \
         to `ResolvedConfig::resolve`, where the precedence is written",
    ),
    (
        "crates/meka-base/src/paths.rs",
        "`MEKA_CONFIG_DIR` and `MEKA_DATA_DIR` locate the config file itself, so they are read \
         before it",
    ),
];

/// A `MEKA_*` variable is read where [`ENVIRONMENT_READERS`] says and nowhere else, so the
/// precedence the config module states cannot be contradicted by a reader three modules away, and
/// every layer below the hosts takes its settings as values. Matched by the literal name, which is
/// how every such read is spelled.
#[test]
fn production_code_reads_meka_variables_only_where_the_ledger_says() {
    let root = workspace_root();
    let files = workspace_production_files(root);

    let allowed: BTreeSet<&str> = ENVIRONMENT_READERS.iter().map(|(file, _)| *file).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).expect("read a source file");
        let code = strip_test_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        if code.contains("var(\"MEKA_") || code.contains("var_os(\"MEKA_") {
            if allowed.contains(relative.as_str()) {
                seen.insert(relative);
            } else {
                violations.push(format!("{relative} reads a MEKA_ variable"));
            }
        }
    }

    for (file, _) in ENVIRONMENT_READERS {
        if !seen.contains(*file) {
            violations.push(format!(
                "{file} no longer reads a MEKA_ variable; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "environment reads outside the ledger:\n  {}",
        violations.join("\n  ")
    );
}

/// Files whose production code may read the wall clock itself, and why. The same kind of ledger as
/// [`ENVIRONMENT_READERS`]: an entry that stops being true fails the test too.
const WALL_CLOCK_READERS: &[(&str, &str)] = &[
    (
        "crates/meka-tools/src/background.rs",
        "display: how long a task ran, and the time a report's header shows",
    ),
    (
        "crates/meka/src/cli/background.rs",
        "display: how long a task ran or has been running",
    ),
    (
        "crates/meka-acp/src/requests.rs",
        "display: how long a task ran or has been running, as an editor's `/task` shows it",
    ),
    (
        "crates/meka/src/cli/memory.rs",
        "display: ages and expiries in a listing",
    ),
    (
        "crates/meka-host/src/render/schedule.rs",
        "display: how far off a schedule's next fire is",
    ),
    ("crates/meka-base/src/clock.rs", "the system clock itself"),
    (
        "crates/meka-base/src/config.rs",
        "record: when `config.toml` was read",
    ),
    (
        "crates/meka-base/src/error.rs",
        "a provider's reset time turned into a wait; the provider layer holds no clock",
    ),
    (
        "crates/meka-http/src/webhook.rs",
        "record: when a webhook was sent",
    ),
    (
        "crates/meka-tui/src/model.rs",
        "display: the screen's turn timer and the stamps it draws",
    ),
    (
        "crates/meka-tui/src/screen.rs",
        "display: the screen's elapsed times",
    ),
    (
        "crates/meka-runtime/src/installation/account.rs",
        "a login's token expiry, told on the wall clock",
    ),
    (
        "crates/meka-mcp/src/resource_updates.rs",
        "record: when a resource changed",
    ),
    (
        "crates/meka-base/src/memory.rs",
        "record: the `created` an imported memory lacks",
    ),
    (
        "crates/meka-agent/src/prompt.rs",
        "display: the `Date:` line and the retention horizon the model reads",
    ),
    (
        "crates/meka-provider/src/credential.rs",
        "token expiry arithmetic; the provider layer holds no clock",
    ),
    ("crates/meka-host/src/relay.rs", "record: a log line's time"),
    (
        "crates/meka-host/src/render/status.rs",
        "display: how long until a quota resets",
    ),
    (
        "crates/meka-base/src/schedule.rs",
        "validation: whether a timing ever fires again",
    ),
    (
        "crates/meka-store/src/migrations.rs",
        "a frozen migration step, which is never edited",
    ),
    (
        "crates/meka-tools/src/memory.rs",
        "display: age captions in what a memory tool returns",
    ),
    (
        "crates/meka-tools/src/schedule.rs",
        "display: how far off a schedule's next fire is",
    ),
];

/// The wall clock is read where [`WALL_CLOCK_READERS`] says and nowhere else. Whatever decides or
/// records by the time reads the store's clock (`store.clock().now()`), so a stamp and the judgment
/// made of it come from one clock and a test can hold it; a read that only shows a time, or belongs
/// to a layer that holds no clock, is argued for in the ledger. Matched by the three spellings a
/// wall-clock read takes.
#[test]
fn production_code_reads_the_wall_clock_only_where_the_ledger_says() {
    let root = workspace_root();
    let files = workspace_production_files(root);

    let allowed: BTreeSet<&str> = WALL_CLOCK_READERS.iter().map(|(file, _)| *file).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).expect("read a source file");
        let code = strip_test_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        // Spelled in halves so this file does not match itself.
        let reads = ["Utc", "SystemTime", "Local"]
            .iter()
            .any(|clock| code.contains(&[clock, "::now"].concat()));
        if reads {
            if allowed.contains(relative.as_str()) {
                seen.insert(relative);
            } else {
                violations.push(format!("{relative} reads the wall clock"));
            }
        }
    }

    for (file, _) in WALL_CLOCK_READERS {
        if !seen.contains(*file) {
            violations.push(format!(
                "{file} no longer reads the wall clock; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "wall-clock reads outside the ledger:\n  {}",
        violations.join("\n  ")
    );
}

/// Every label Meka renders into text a model or a client reads, and the one file whose production
/// code may spell it, the file that renders it. The migration module reads the old spellings
/// through frozen copies of its own and is not listed. An entry that stops being true fails the
/// test too.
const LABELS: &[(&str, &str)] = &[
    ("[Meka harness]", "crates/meka-base/src/conversation.rs"),
    // With its attribute: a tool's description names the tag to the model as `<large-output>`.
    (
        "<large-output name=",
        "crates/meka-base/src/conversation.rs",
    ),
    (
        "[Conversation summary from session compaction]",
        "crates/meka-agent/src/compaction.rs",
    ),
    (
        "[Messages received, as written, oldest first]",
        "crates/meka-agent/src/compaction.rs",
    ),
    (
        "[End of messages received]",
        "crates/meka-agent/src/compaction.rs",
    ),
    ("[Message from ", "crates/meka-agent/src/prompt.rs"),
    ("[Message arrived ", "crates/meka-agent/src/prompt.rs"),
    ("[Schedule ", "crates/meka-agent/src/prompt.rs"),
    ("[Late by ", "crates/meka-agent/src/prompt.rs"),
    ("[Gate output]", "crates/meka-agent/src/prompt.rs"),
    ("Tool error: ", "crates/meka-tools/src/tools.rs"),
    ("[Meka]", "crates/meka-acp/src/messages.rs"),
    ("[Meka warn]", "crates/meka-acp/src/messages.rs"),
    (
        "[No message content]",
        "crates/meka-provider/src/anthropic/shared.rs",
    ),
    // By its closing tag: the identity block the `google-ai-subscription` envelope opens with
    // names the opening one to the model, as the client's own does.
    (
        "</USER_REQUEST>",
        "crates/meka-provider/src/google/generate_content_wire.rs",
    ),
    (
        "<ADDITIONAL_METADATA>",
        "crates/meka-provider/src/google/generate_content_wire.rs",
    ),
];

/// A label is spelled by the file that renders it and nowhere else, so nothing reads meaning back
/// out of text Meka wrote: what a reader needs to know is a block's type or a field. Matched by
/// the label's literal text, which a comparison, a prefix check, a regular expression and a
/// query would all have to spell.
#[test]
fn a_label_is_spelled_only_where_it_is_rendered() {
    let root = workspace_root();
    let files = workspace_production_files(root);

    let mut seen: BTreeSet<(&str, String)> = BTreeSet::new();
    let mut violations = Vec::new();
    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        if relative == "crates/meka-store/src/migrations.rs" {
            continue;
        }
        let source = fs::read_to_string(path).expect("read a source file");
        let code = strip_test_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for (label, renderer) in LABELS {
            if !code.contains(label) {
                continue;
            }
            if relative == *renderer {
                seen.insert((label, relative.clone()));
            } else {
                violations.push(format!(
                    "{relative} spells {label:?}, which {renderer} renders"
                ));
            }
        }
    }
    for (label, renderer) in LABELS {
        if !seen.contains(&(*label, renderer.to_string())) {
            violations.push(format!(
                "{renderer} no longer spells {label:?}; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "labels spelled outside their renderer:\n  {}",
        violations.join("\n  ")
    );
}

/// Where a tool may read a call's arguments without the shared readers in
/// `crates/meka-tools/src/util.rs`: the file, the one function in it that may, and why. A function
/// that stops reading raw fails the test too.
const RAW_ARGUMENT_READERS: &[(&str, &str, &str)] = &[
    (
        "crates/meka-tools/src/registry.rs",
        "requested_tool_names",
        "reads recorded calls as well as live ones, so what is not a name is dropped rather than \
         refused; a blank one is dropped by `text::is_blank` on the spot",
    ),
    (
        "crates/meka-tools/src/scratchpad.rs",
        "requested_entry",
        "reads the carrier's name off a recorded call or a live one whose argument types were \
         checked at admission, so what is not a name is dropped; a blank one is excluded by \
         `text::is_blank` on the spot",
    ),
];

/// An argument is read through the readers in `crates/meka-tools/src/util.rs` everywhere but inside
/// the functions [`RAW_ARGUMENT_READERS`] names, so blank means "left out" and a wrong type is
/// refused by one definition rather than one per tool. Matched on the spellings a raw read takes:
/// any `.get(...)` or `["field"]` on a value named `input`, ending in `input`, or `arguments`, and
/// `.get(...)` on any value chained into `as_str` or read as a number or a boolean.
#[test]
fn tool_arguments_are_read_through_the_shared_readers() {
    let root = workspace_root();
    // The tools' own files: the tools crate's but for its root and the modules it holds beside
    // the root, which are not the tools'.
    let tools = root.join("crates/meka-tools/src");
    let beside = BESIDE_THE_ROOT
        .iter()
        .find(|(module, _)| *module == "tools")
        .map_or(&[][..], |(_, beside)| *beside);
    let mut files = Vec::new();
    production_files(&tools, &mut files);
    files.retain(|path| {
        let inside = path
            .strip_prefix(&tools)
            .expect("a path under the tools crate's src/")
            .to_string_lossy()
            .replace('\\', "/");
        let first = inside.split('/').next().expect("a non-empty path");
        let module = first.strip_suffix(".rs").unwrap_or(first);
        inside != "tools.rs" && !beside.contains(&module)
    });
    files.sort();

    let raw_read = regex::Regex::new(
        r#"\b(?:[a-z_]*input|arguments)\s*(?:\.\s*get\s*\(|\[\s*")|\.get\((?:"[a-z_]+"|[A-Za-z_:]+)\)\)?\s*\.and_then\((?:serde_json::Value::as_str|\|[a-z_]+\|\s*[a-z_]+\.as_str\(\))\)|\.get\((?:"[a-z_]+"|[A-Za-z_:]+)\)(?s:.){0,240}?(?:as_u64|as_i64|as_f64|as_bool)\b"#,
    )
    .expect("a valid pattern");
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        if relative == "crates/meka-tools/src/util.rs" {
            continue;
        }
        let source = fs::read_to_string(path).expect("read a source file");
        // A comment line is kept blank, so a line counted in the code is the line in the file.
        let code = strip_test_code(&source)
            .lines()
            .map(|line| {
                if line.trim_start().starts_with("//") {
                    ""
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        // A function's body runs from its `fn name(` to the first line that is a lone `}`.
        let allowed: Vec<(&str, std::ops::Range<usize>)> = RAW_ARGUMENT_READERS
            .iter()
            .filter(|(file, ..)| *file == relative)
            .filter_map(|(_, function, _)| {
                let start = code.find(&format!("fn {function}("))?;
                let end = code[start..]
                    .find("\n}\n")
                    .map_or(code.len(), |offset| start + offset);
                Some((*function, start..end))
            })
            .collect();
        for found in raw_read.find_iter(&code) {
            match allowed
                .iter()
                .find(|(_, range)| range.contains(&found.start()))
            {
                Some((function, _)) => {
                    seen.insert((relative.clone(), function.to_string()));
                }
                None => {
                    let line = code[..found.start()].matches('\n').count() + 1;
                    let read = found
                        .as_str()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ");
                    violations.push(format!(
                        "{relative}:{line} reads an argument without the shared readers: `{read}`"
                    ));
                }
            }
        }
    }

    for (file, function, _) in RAW_ARGUMENT_READERS {
        if !seen.contains(&(file.to_string(), function.to_string())) {
            violations.push(format!(
                "{file}: `{function}` no longer reads an argument raw; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "raw argument reads outside the ledger:\n  {}",
        violations.join("\n  ")
    );
}

/// Every file that starts a process, with how the door in `crates/meka-base/src/process.rs` reaches
/// what it starts. The door is what puts a child behind Meka in the line for memory, so a spawn it
/// does not reach is a command that can take Meka down with it.
const PROCESS_STARTERS: &[(&str, &str)] = &[
    (
        "crates/meka-tools/src/shell.rs",
        "`shell_execute`, through `process::spawn_tree_with_pre_exec` on Unix and \
         `process::spawn_tree` on Windows",
    ),
    (
        "crates/meka-tui/src/screen.rs",
        "the screen's `!command`, through `process::spawn_tree`; the browser it opens for a URL a \
         server asks for (`open::that_detached`) is the user's own and stays outside, since a job \
         would close it with the call",
    ),
    (
        "crates/meka-runtime/src/scheduler.rs",
        "a schedule's shell gate, through `process::spawn_tree`",
    ),
    (
        "crates/meka-mcp/src/transport.rs",
        "a stdio MCP server, which rmcp spawns between `process::prepare` and `process::adopt` in \
         the connector, and the `headers_helper`, through `process::spawn_tree`",
    ),
    (
        "crates/meka-base/src/sandbox/bubblewrap.rs",
        "the Bubblewrap smoke test, through `process::spawn_with_pre_exec`",
    ),
    (
        "crates/meka-base/src/sandbox/windows.rs",
        "a confined Windows command, created suspended and assigned to the job \
         `process::open_job` makes before it runs",
    ),
    (
        "crates/meka-base/src/sandbox/landlock.rs",
        "`meka confine` becomes the command by `exec` inside the sandbox and inherits what the \
         door set on Bubblewrap",
    ),
    (
        "crates/meka-base/src/entry.rs",
        "the user's own editor, opened for the user at a prompt and never under `meka serve`: not \
         a command run on the model's behalf, and on Windows a job would take an editor that \
         forks a window down when the file closes",
    ),
    (
        "crates/meka-agent/src/prompt.rs",
        "`sw_vers` on macOS, where the door has nothing to do",
    ),
];

/// Production code starts a process only where [`PROCESS_STARTERS`] says, so a new spawn site is
/// placed behind the door, or argued out of it, in the ledger rather than slipped in. Matched
/// where the command is built rather than where it is spawned, so a file that builds one another
/// crate spawns is listed for it.
#[test]
fn production_code_starts_a_process_only_where_the_ledger_says() {
    let root = workspace_root();
    let files = workspace_production_files(root);

    let allowed: BTreeSet<&str> = PROCESS_STARTERS.iter().map(|(file, _)| *file).collect();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).expect("read a source file");
        let code = strip_test_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        if starts_a_process(&code) {
            if allowed.contains(relative.as_str()) {
                seen.insert(relative);
            } else {
                violations.push(format!("{relative} starts a process outside the door"));
            }
        }
    }

    for (file, _) in PROCESS_STARTERS {
        if !seen.contains(*file) {
            violations.push(format!(
                "{file} no longer starts a process; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "process starts outside the ledger:\n  {}",
        violations.join("\n  ")
    );
}

/// Whether `code` builds a command or creates a process: a `Command::new(` that is not the tail
/// of a longer name (`AvailableCommand::new(` is ACP's), a `CreateProcess` call that is not the
/// `CreateProcessSecurityEnvironment` export (an environment, not a process), or the `open`
/// crate's `open::that` and its variants, which start the platform's opener.
fn starts_a_process(code: &str) -> bool {
    if code.contains("open::that")
        || code
            .match_indices("CreateProcess")
            .any(|(at, _)| !code[at..].starts_with("CreateProcessSecurityEnvironment"))
    {
        return true;
    }
    code.match_indices("Command::new(").any(|(at, _)| {
        code[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !(before.is_alphanumeric() || before == '_'))
    })
}

/// `Directories::from_environment` is the one way to the developer's own installation, so a test
/// that spells it reads their `config.toml` and opens their `meka.db`, migrating it on the way in;
/// `Environment::from_process` hands a test whatever the shell running `cargo test` exports. Only
/// `main` calls either; a test builds `Directories::new` over a temporary directory and an
/// `Environment` of the fields it means.
#[test]
fn only_main_reads_the_installation_and_the_environment() {
    // Spelled in two halves so this file does not match itself.
    let readers = [
        ["Directories::", "from_environment("].concat(),
        ["Environment::", "from_process("].concat(),
    ];
    let root = workspace_root();
    let mut files = Vec::new();
    for directory in source_directories(root) {
        source_files(&directory, &mut files);
    }
    source_files(&root.join("crates/meka/tests"), &mut files);
    files.sort();
    let mut violations = Vec::new();
    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        if relative == "crates/meka/src/main.rs" {
            continue;
        }
        let source = fs::read_to_string(path).expect("read a source file");
        let code: String = source
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::split_whitespace)
            .collect();
        for call in &readers {
            if code.contains(call.as_str()) {
                violations.push(format!("{relative} calls {call}"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "the installation or the environment is read outside main:\n  {}",
        violations.join("\n  ")
    );
}

/// The entry points that stay single, each with the one file whose production code calls it and
/// what that caller owns. A second caller would be a second owner: of a turn's lifecycle, of making
/// a stored session resident, of how the process ends.
const SINGLE_CALLERS: &[(&str, &str, &str)] = &[
    (
        ".run_turn(",
        "crates/meka-runtime/src/session.rs",
        "the engine's turn, which a session's task alone runs, admitting it before and settling \
         it after",
    ),
    (
        ".open_session_row(",
        "crates/meka-runtime/src/process.rs",
        "a stored session's lock and row, which the runtime alone takes as it makes the session \
         resident",
    ),
    (
        "process::exit(",
        "crates/meka/src/main.rs",
        "the process ending with a status of its own, which `main` alone decides: a `meka \
         confine` that could not become its command, an interrupt, a failure a host has already \
         reported",
    ),
];

/// Production code calls each entry point of [`SINGLE_CALLERS`] in its one file and nowhere else,
/// so a second caller is argued for in the ledger rather than slipped in. An entry whose file
/// stops calling it fails too.
#[test]
fn an_entry_point_that_stays_single_is_called_from_one_file() {
    let root = workspace_root();
    let files = workspace_production_files(root);
    let mut called: BTreeSet<&str> = BTreeSet::new();
    let mut violations = Vec::new();

    for path in &files {
        let relative = path
            .strip_prefix(root)
            .expect("a path under the workspace's root")
            .to_string_lossy()
            .replace('\\', "/");
        let source = fs::read_to_string(path).expect("read a source file");
        // Without whitespace, so a call rustfmt broke before its dot is still one.
        let code: String = strip_test_code(&source)
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::split_whitespace)
            .collect();
        for (call, caller, _) in SINGLE_CALLERS {
            if !code.contains(call) {
                continue;
            }
            if relative == *caller {
                called.insert(call);
            } else {
                violations.push(format!(
                    "{relative} calls `{call}`, which {caller} alone calls"
                ));
            }
        }
    }

    for (call, caller, _) in SINGLE_CALLERS {
        if !called.contains(call) {
            violations.push(format!(
                "{caller} no longer calls `{call}`; remove it from the ledger"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "calls outside the ledger of single callers:\n  {}",
        violations.join("\n  ")
    );
}

/// A path to an item at the crate root is an edge to a name with no rank, and is seen as one.
#[test]
fn a_root_item_is_an_edge() {
    let edges = edges_of("fn f() -> crate::AlreadyReported { crate::error::x() }");
    let expected: BTreeSet<String> = ["AlreadyReported", "error"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(edges, expected);
}

#[test]
fn code_is_not_an_edge() {
    let source = "use crate::store::Store;\n#[cfg(test)]\nmod tests {\n    use crate::host::Sessions;\n    let close = \"\\n    }\\n\"; let open = '{'; // a brace: }\n    let raw = r#\"}\"#;\n}\n#[cfg(test)]\nuse crate::cli::Cli;\n#[cfg(test)]\n#[allow(dead_code)]\nfn helper() { crate::render::x(); }\nfn kept() { crate::agent::y(); }\n";
    let edges = edges_of(&strip_test_code(source));
    let expected: BTreeSet<String> = ["store", "agent"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    assert_eq!(edges, expected);
}

/// A test module is known by its parent's declaration, whatever stands between the attribute and
/// the `mod`, and a module declared without the attribute is production code.
#[test]
fn a_test_module_is_known_by_its_declaration() {
    let source = "mod kept;\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\n#[allow(dead_code)]\n/// Why.\nmod windows_tests;\n#[cfg(test)]\nmod inline { }\n";
    assert!(declares_test_module(source, "tests"));
    assert!(declares_test_module(source, "windows_tests"));
    assert!(!declares_test_module(source, "kept"));
    assert!(!declares_test_module(source, "inline"));

    let quoted = "/// Beside `#[cfg(test)]\n/// mod fake;` below.\nmod fake;\n";
    assert!(
        !declares_test_module(quoted, "fake"),
        "an attribute quoted in a comment declares nothing"
    );
    let swapped =
        "#[cfg(not(test))]\nmod backend;\n#[cfg(test)]\n#[path = \"fake.rs\"]\nmod backend;\n";
    assert!(
        !declares_test_module(swapped, "backend"),
        "a module the product build also declares is product code"
    );
}

/// A test-only item with no body ends at its `;`, whatever its text holds: a constant quoting a
/// JSON document must not take the product code after it out of sight.
#[test]
fn a_test_only_constant_holding_a_brace_ends_at_its_semicolon() {
    let source = "#[cfg(test)]\nconst QUOTED: &str = \"{\\\"open\\\": true\";\nfn kept() { crate::agent::y(); }\n#[cfg(test)]\nmod tests {}\n";
    let edges = edges_of(&strip_test_code(source));
    let expected: BTreeSet<String> = ["agent"].iter().map(|s| (*s).to_string()).collect();
    assert_eq!(edges, expected);
}

/// A test-only part of an item ends where the part does, so the product code after it stays in
/// sight: a field, whatever commas its type holds; a match arm, with or without a block; a
/// statement; a block; a field of a literal; an argument.
#[test]
fn a_test_only_part_of_an_item_ends_where_the_part_does() {
    let kept: BTreeSet<String> = ["agent"].iter().map(|s| (*s).to_string()).collect();
    for source in [
        "struct S {\n    #[cfg(test)]\n    hold: Map<crate::store::K, V>,\n}\nfn kept() { crate::agent::y(); }\n",
        "struct S {\n    #[cfg(test)]\n    pub(crate) publisher: crate::store::K\n}\nfn kept() { crate::agent::y(); }\n",
        "enum E {\n    #[cfg(test)]\n    Held { by: crate::store::K },\n    Kept(crate::agent::Y),\n}\n",
        "match c {\n    #[cfg(test)]\n    C::A { .. } => crate::store::x(),\n    C::B => crate::agent::y(),\n}\n",
        "match c {\n    #[cfg(test)]\n    C::A { .. } | C::D if held => {\n        crate::store::x();\n    }\n    C::B => crate::agent::y(),\n}\n",
        "fn f() {\n    #[cfg(test)]\n    crate::store::x(|held| { held.wait() }).await;\n    crate::agent::y();\n}\n",
        "fn f() {\n    #[cfg(test)]\n    if held {\n        crate::store::x();\n    } else {\n        crate::store::z();\n    }\n    crate::agent::y();\n}\n",
        "S {\n    #[cfg(test)]\n    hold: crate::store::x::<Vec<u8>>(1, 2),\n    kept: crate::agent::y(),\n}\n",
        "f(\n    #[cfg(test)]\n    crate::store::x(),\n    crate::agent::y(),\n)\n",
    ] {
        assert_eq!(edges_of(&strip_test_code(source)), kept, "{source}");
    }
}

/// The spawn matcher takes a command however its path is spelled, a raw process creation and
/// the `open` crate's launcher, and leaves a longer name that merely ends in `Command` alone.
#[test]
fn a_longer_name_ending_in_command_is_not_a_process_start() {
    assert!(starts_a_process(
        "let mut command = std::process::Command::new(\"sh\");"
    ));
    assert!(starts_a_process("let mut command = Command::new(program);"));
    assert!(starts_a_process("CreateProcessAsUserW(token, ..)"));
    assert!(!starts_a_process(
        "export(c\"CreateProcessSecurityEnvironment\")?"
    ));
    assert!(starts_a_process("open::that(&question.url)"));
    assert!(starts_a_process("open::that_detached(&url)"));
    assert!(!starts_a_process(
        "AvailableCommand::new(command.name, command.help)"
    ));
    assert!(!starts_a_process("my_command::new()"));
}

/// The hosts, what they share, and the shell's commands, by path: a file is a host's when it
/// is `<path>.rs` or under `<path>/`. Its production code names no crate below the runtime but as
/// [`HOST_LEDGER`] allows; what a host presents of those layers, it names where the runtime
/// re-exports it, beside the door that hands it out.
const HOSTS: &[&str] = &[
    "crates/meka/src/oneshot",
    "crates/meka/src/cli",
    "crates/meka-host/src",
    "crates/meka-http/src",
    "crates/meka-acp/src",
    "crates/meka-tui/src",
];

/// The crates below the runtime, which a host reaches only through it. `meka_base` is not
/// among them: its model is every layer's.
const BELOW_THE_RUNTIME: &[&str] = &[
    "meka_store",
    "meka_agent",
    "meka_tools",
    "meka_provider",
    "meka_mcp",
];

/// The skill store's writes, which `meka_base` holds and the runtime's skills door is the one way
/// to: a host that called one would write around it.
const SKILL_WRITERS: &[&str] = &["write_skill", "write_skill_body", "delete_skill"];

/// What a host may name below the runtime, and why: `(file, what it names, why)`. An
/// honest ledger like [`TOLERATED`]: an entry that stops being true fails the test too.
const HOST_LEDGER: &[(&str, &str, &str)] = &[
    (
        "crates/meka/src/cli/account.rs",
        "meka_provider",
        "`default_base_url`, the endpoint `add` prompts with, and `chatgpt_base_url_shape`, which \
         refuses an endpoint `add` could not reach ahead of the login: the account's edits stay \
         `installation`'s, on the store `main` opens",
    ),
    (
        "crates/meka/src/cli/account.rs",
        "meka_store",
        "`AuthCredential`, which `add` and `login` acquire at the terminal, and the `Store` and \
         `TokenStore` the four edits write credentials through: the account's edits stay \
         `installation`'s, on the store `main` opens",
    ),
    (
        "crates/meka/src/cli/mcp.rs",
        "meka_mcp",
        "`McpClientContext`, the client `tools` and `reconnect` connect for one command, the cap \
         on a server's tools `tools` warns by, and `add`'s probe of a server's auth: `meka mcp` \
         stays `installation`'s, with a client of its own",
    ),
    (
        "crates/meka/src/cli/mcp.rs",
        "meka_store",
        "the `Store` and `TokenStore` `main` opens, which every `meka mcp` command reads \
         credentials from and its edits write them through, and `McpCredentialKind`, the kind \
         `login` stores a secret as: `meka mcp` stays `installation`'s",
    ),
    (
        "crates/meka/src/cli/profile.rs",
        "meka_store",
        "the `Store` `main` opens, which `remove` counts the sessions it would strand in and \
         `rename` moves the name through: the profile's edits stay `installation`'s",
    ),
];

/// Whether `name` stands in `code` as a whole identifier: not part of a longer one on either side.
fn names_identifier(code: &str, name: &str) -> bool {
    let is_identifier = |character: char| character.is_ascii_alphanumeric() || character == '_';
    code.match_indices(name).any(|(at, _)| {
        let before = code[..at].chars().next_back();
        let after = code[at + name.len()..].chars().next();
        !before.is_some_and(is_identifier) && !after.is_some_and(is_identifier)
    })
}

/// What `source`, production code of a host, names below the runtime: each crate of
/// [`BELOW_THE_RUNTIME`] it names, and `meka_base::skills::<writer>` for each of [`SKILL_WRITERS`]
/// it names through the skills module, as a path or in a `use` group, an entry imported `as` an
/// alias by its own name and a glob as naming every writer. Test code and comments are not read.
///
/// It reads names, not what they resolve to, so it does not follow a module imported under an
/// alias (`use meka_base::skills as s;` and then `s::write_skill`), a glob over a parent that
/// holds a writer (`use super::*;`), or a field of a struct the host still holds that reaches
/// below the runtime.
fn names_below_the_runtime(source: &str) -> BTreeSet<String> {
    let code = strip_test_code(source)
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut named: BTreeSet<String> = BELOW_THE_RUNTIME
        .iter()
        .filter(|krate| names_identifier(&code, krate))
        .map(|krate| (*krate).to_string())
        .collect();
    let mut through_skills: BTreeSet<&str> = BTreeSet::new();
    for (at, _) in code.match_indices("skills::") {
        let rest = &code[at + "skills::".len()..];
        match rest.strip_prefix('{') {
            Some(group) => {
                let (inner, _) = split_group(group);
                for entry in top_level_entries(inner) {
                    let imported = entry.split_whitespace().next().unwrap_or("");
                    through_skills.extend(
                        SKILL_WRITERS
                            .iter()
                            .filter(|writer| imported == "*" || imported == **writer),
                    );
                }
            }
            None => through_skills.extend(SKILL_WRITERS.iter().filter(|writer| {
                let path = rest.split(['(', ';', ',', ' ']).next().unwrap_or("");
                path == "*" || names_identifier(path, writer)
            })),
        }
    }
    named.extend(
        through_skills
            .into_iter()
            .map(|writer| format!("meka_base::skills::{writer}")),
    );
    named
}

/// The violations of the hosts' rule over `files`, `(path from the workspace's root, its
/// source)`: what each host's file names below the runtime that `ledger` does not allow, and
/// each entry of `ledger` that no longer holds.
fn host_violations(
    files: &[(String, String)],
    hosts: &[&str],
    ledger: &[(&str, &str, &str)],
) -> Vec<String> {
    let is_a_host = |relative: &str| {
        hosts.iter().any(|host| {
            relative == format!("{host}.rs") || relative.starts_with(&format!("{host}/"))
        })
    };
    let mut violations = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for (relative, source) in files {
        if !is_a_host(relative) {
            continue;
        }
        for named in names_below_the_runtime(source) {
            if ledger
                .iter()
                .any(|(file, allowed, _)| file == relative && *allowed == named)
            {
                seen.insert((relative.clone(), named));
                continue;
            }
            violations.push(format!(
                "{relative} names {named}, which is below the runtime; reach it through the runtime"
            ));
        }
    }
    for (file, allowed, _) in ledger {
        if !seen.contains(&((*file).to_string(), (*allowed).to_string())) {
            violations.push(format!(
                "{file} does not name {allowed}; remove it from the host ledger"
            ));
        }
    }
    violations
}

/// A host names nothing below the runtime but as the ledger allows.
#[test]
fn a_host_names_no_crate_below_the_runtime_but_as_the_ledger_allows() {
    let root = workspace_root();
    let files: Vec<(String, String)> = workspace_production_files(root)
        .into_iter()
        .map(|path| {
            let relative = path
                .strip_prefix(root)
                .expect("a path under the workspace's root")
                .to_string_lossy()
                .replace('\\', "/");
            (
                relative,
                fs::read_to_string(&path).expect("read a source file"),
            )
        })
        .collect();
    let violations = host_violations(&files, HOSTS, HOST_LEDGER);
    assert!(
        violations.is_empty(),
        "a host reaches below the runtime:\n  {}",
        violations.join("\n  ")
    );
}

/// The skill store's writes have one door each in `SkillCache` (`write`, `write_body`, `delete`),
/// which holds every rule of the write and runs it off the runtime's workers; the model's tools
/// write through it, so a rule the door gains reaches them as it reaches the hosts, and name none
/// of [`SKILL_WRITERS`].
#[test]
fn the_tools_write_skills_through_the_skill_cache() {
    let root = workspace_root();
    let tools = root.join("crates/meka-tools/src");
    let named: Vec<String> = workspace_production_files(root)
        .into_iter()
        .filter(|path| path.starts_with(&tools))
        .flat_map(|path| {
            let source = fs::read_to_string(&path).expect("read a source file");
            names_below_the_runtime(&source)
                .into_iter()
                .filter(|named| named.starts_with("meka_base::skills::"))
                .map(move |named| {
                    let relative = path.strip_prefix(root).unwrap_or(&path).display();
                    format!("{relative} names {named}")
                })
        })
        .collect();
    assert!(
        named.is_empty(),
        "a tool writes a skill around `SkillCache`:\n  {}",
        named.join("\n  ")
    );
}

/// The rule over a fixture: a host that names the store, or a skill writer through the base
/// by name, alias or glob, is refused, a ledger entry allows what it names, and one that no longer
/// holds is refused. Not read: a file outside the list or whose path only begins as a listed one's,
/// a comment, test code, and a name that only begins as a crate's below the runtime.
#[test]
fn a_host_that_names_the_store_is_refused() {
    let file = |path: &str, source: &str| (path.to_string(), source.to_string());
    let files = vec![
        file("src/host/held.rs", "use meka_store::Store;\nfn open() {}\n"),
        file(
            "src/host/held/write.rs",
            "use meka_base::skills::{SkillIndex, write_skill};\nfn edit() { \
             meka_base::skills::delete_skill(root, name); }\n",
        ),
        file(
            "src/host/held/allowed.rs",
            "fn usage() -> meka_provider::AccountUsage { todo!() }\n",
        ),
        file(
            "src/host/held/clean.rs",
            "// meka_store is named in a comment\nuse meka_base::skills::SkillIndex;\n\
             #[cfg(test)]\nmod tests {\n    use meka_store::Store;\n}\n",
        ),
        file(
            "src/host/held/alias.rs",
            "use meka_base::skills::{SkillIndex, write_skill_body as body};\n",
        ),
        file("src/host/held/glob.rs", "use meka_base::skills::*;\n"),
        file(
            "src/host/held/near.rs",
            "fn open() { meka_store_extra::open(); }\n",
        ),
        file("src/host/stays.rs", "use meka_store::Store;\n"),
        file("src/host/held_too.rs", "use meka_store::Store;\n"),
    ];
    let ledger: &[(&str, &str, &str)] = &[
        (
            "src/host/held/allowed.rs",
            "meka_provider",
            "a fixture's allowance",
        ),
        (
            "src/host/held/gone.rs",
            "meka_mcp",
            "a fixture's stale entry",
        ),
    ];
    let violations = host_violations(&files, &["src/host/held"], ledger);
    assert_eq!(violations, vec![
        "src/host/held.rs names meka_store, which is below the runtime; reach it through the \
         runtime"
            .to_string(),
        "src/host/held/write.rs names meka_base::skills::delete_skill, which is below the \
         runtime; reach it through the runtime"
            .to_string(),
        "src/host/held/write.rs names meka_base::skills::write_skill, which is below the runtime; \
         reach it through the runtime"
            .to_string(),
        "src/host/held/alias.rs names meka_base::skills::write_skill_body, which is below the \
         runtime; reach it through the runtime"
            .to_string(),
        "src/host/held/glob.rs names meka_base::skills::delete_skill, which is below the \
         runtime; reach it through the runtime"
            .to_string(),
        "src/host/held/glob.rs names meka_base::skills::write_skill, which is below the runtime; \
         reach it through the runtime"
            .to_string(),
        "src/host/held/glob.rs names meka_base::skills::write_skill_body, which is below the \
         runtime; reach it through the runtime"
            .to_string(),
        "src/host/held/gone.rs does not name meka_mcp; remove it from the host ledger".to_string(),
    ]);
}
