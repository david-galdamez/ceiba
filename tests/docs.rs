//! Keeps the markdown files correct (phase 14):
//!
//! 1. every relative link and `#anchor` points to something that exists;
//! 2. every `ceiba` block is a real `ceiba-repl` session;
//! 3. the error codes and opcodes of the wire guide match the code;
//! 4. the option tables of the reference list the long flags of each binary;
//! 5. the limits table of the reference matches the public constants.
//!
//! The commands of the reference are checked in `src/cli/tests.rs`.
//!
//! A `ceiba` block holds at least one command (a line that starts with `$ `),
//! each followed by its exact output. The blocks of one file share one process and one
//! database. Every id in the output is written `<uuid>`, and `<uuid>` in a
//! command is the last id printed. Only stdout is shown: a command that writes
//! to stderr (a syntax error of `clap`) fails the test.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use ceiba::catalog::MAX_NAME_LEN;
use ceiba::document::{MAX_DEPTH, MAX_DOCUMENT_SIZE};
use ceiba::index::spec::{MAX_INDEX_FIELDS, MAX_INDEXES};
use ceiba::protocol::ErrorCode;
use ceiba::query::{
    MAX_FILTER_CLAUSES, MAX_GROUP_FIELDS, MAX_IN_LEN, MAX_PATH_SEGMENTS, MAX_PIPELINE_STAGES,
    MAX_PROJECTION_PATHS, MAX_SORT_KEYS, MAX_STAGE_BYTES, MAX_UPDATE_PATHS,
};
use ceiba::storage::btree::node::max_key_len;
use ceiba::storage::pager::types::PageSize;

#[path = "support/repl_session.rs"]
mod repl_session;

use repl_session::{Session, last_uuid, scan_uuids};

const ROOT: &str = env!("CARGO_MANIFEST_DIR");
const WIRE_GUIDE: &str = "docs/guides/wire-protocol.md";
const REFERENCE: &str = "docs/guides/reference.md";

// ---------------------------------------------------------------------------
// Markdown
// ---------------------------------------------------------------------------

/// A fenced code block.
struct Block<'a> {
    /// The first word after the opening fence.
    info: &'a str,
    /// Line number of the opening fence, from 1.
    line: usize,
    body: Vec<&'a str>,
    closed: bool,
}

struct Markdown<'a> {
    /// One entry per source line; the lines of code blocks are empty, so the
    /// index still gives the line number.
    prose: Vec<&'a str>,
    blocks: Vec<Block<'a>>,
}

/// Splits `line` into its fence character, fence length and the text after it.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let text = line.trim_start();
    let mark = text.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let rest = text.trim_start_matches(mark);
    let len = text.len().saturating_sub(rest.len());
    (len >= 3).then_some((mark, len, rest.trim()))
}

fn parse_markdown(text: &str) -> Markdown<'_> {
    let mut prose = Vec::new();
    let mut blocks: Vec<Block<'_>> = Vec::new();
    // Fence character, length and indentation of the open block.
    let mut open: Option<(char, usize, usize)> = None;
    for (index, line) in text.lines().enumerate() {
        if let Some((mark, len, indent)) = open {
            prose.push("");
            let Some(block) = blocks.last_mut() else {
                continue;
            };
            if fence(line).is_some_and(|(m, l, rest)| m == mark && l >= len && rest.is_empty()) {
                block.closed = true;
                open = None;
            } else {
                // A block inside a list item is indented like its fence.
                let mut content = line;
                for _ in 0..indent {
                    content = content.strip_prefix(' ').unwrap_or(content);
                }
                block.body.push(content);
            }
        } else if let Some((mark, len, rest)) = fence(line) {
            prose.push("");
            let indent = line.len().saturating_sub(line.trim_start().len());
            open = Some((mark, len, indent));
            blocks.push(Block {
                info: rest.split_whitespace().next().unwrap_or_default(),
                line: index.saturating_add(1),
                body: Vec::new(),
                closed: false,
            });
        } else {
            prose.push(line);
        }
    }
    Markdown { prose, blocks }
}

/// Every markdown file below `dir`, without `target`, hidden directories and
/// symlinks (`CLAUDE.md` is one: its target is found anyway).
fn markdown_files(dir: &Path, found: &mut Vec<PathBuf>) -> anyhow::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let kind = entry.file_type()?;
        if name.starts_with('.') || name == "target" || kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            markdown_files(&entry.path(), found)?;
        } else if name.ends_with(".md") {
            found.push(entry.path());
        }
    }
    Ok(())
}

/// The markdown files of the repository, in a stable order.
fn repo_markdown() -> anyhow::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    markdown_files(Path::new(ROOT), &mut files)?;
    files.sort();
    ensure!(
        files.len() > 10,
        "only {} markdown files found",
        files.len()
    );
    Ok(files)
}

/// The path from the repository root, for messages.
fn short_name(path: &Path) -> String {
    path.strip_prefix(ROOT)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

// ---------------------------------------------------------------------------
// Links and anchors
// ---------------------------------------------------------------------------

/// The anchor GitHub gives to a heading, before the `-1` of repeated ones.
fn slug(heading: &str) -> String {
    // A link in a heading counts with its text only.
    let mut text = String::new();
    let mut rest = heading;
    while let Some((before, after)) = rest.split_once("](") {
        text.push_str(before);
        rest = after.split_once(')').map_or("", |(_, tail)| tail);
    }
    text.push_str(rest);
    text.to_lowercase()
        .chars()
        .filter_map(|c| match c {
            ' ' => Some('-'),
            '-' | '_' => Some(c),
            _ => c.is_alphanumeric().then_some(c),
        })
        .collect()
}

/// Every anchor of a document.
fn anchors(text: &str) -> HashSet<String> {
    let mut found = HashSet::new();
    let mut repeats: HashMap<String, u32> = HashMap::new();
    for line in parse_markdown(text).prose {
        let line = line.trim_start();
        let title = line.trim_start_matches('#');
        let level = line.len().saturating_sub(title.len());
        if !(1..=6).contains(&level) || !title.starts_with(' ') {
            continue;
        }
        let base = slug(title.trim().trim_end_matches('#').trim_end());
        let mut anchor = base.clone();
        while found.contains(&anchor) {
            let n = repeats.entry(base.clone()).or_default();
            *n = n.saturating_add(1);
            anchor = format!("{base}-{n}");
        }
        found.insert(anchor);
    }
    found
}

/// The length in bytes of the text up to and including the next run of exactly
/// `ticks` backticks in the same paragraph.
fn closing_ticks(text: &str, ticks: usize) -> Option<usize> {
    let mut rest = text.split("\n\n").next()?;
    let mut used: usize = 0;
    loop {
        let start = rest.find('`')?;
        let run = rest.get(start..)?;
        let after = run.trim_start_matches('`');
        let len = run.len().saturating_sub(after.len());
        used = used.saturating_add(start).saturating_add(len);
        if len == ticks {
            return Some(used);
        }
        rest = after;
    }
}

/// Blanks the code spans, keeping the newlines.
fn mask_code_spans(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let (before, run) = rest.split_at(start);
        out.push_str(before);
        let after = run.trim_start_matches('`');
        let ticks = run.len().saturating_sub(after.len());
        if let Some((code, tail)) =
            closing_ticks(after, ticks).and_then(|end| after.split_at_checked(end))
        {
            out.extend(code.chars().filter(|c| *c == '\n'));
            out.push(' ');
            rest = tail;
        } else {
            out.extend(std::iter::repeat_n('`', ticks));
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// The destination at the start of `text`, which follows `](` or `]: `.
fn destination(text: &str) -> &str {
    if let Some(angled) = text.strip_prefix('<') {
        return angled.split('>').next().unwrap_or_default();
    }
    let mut depth: u32 = 0;
    let end = text.find(|c: char| {
        match c {
            '(' => depth = depth.saturating_add(1),
            ')' if depth == 0 => return true,
            ')' => depth = depth.saturating_sub(1),
            _ => return c.is_whitespace(),
        }
        false
    });
    end.and_then(|end| text.get(..end)).unwrap_or(text)
}

/// `(line, destination)` of every link, image and reference definition.
fn links(markdown: &Markdown<'_>) -> Vec<(usize, String)> {
    let text = mask_code_spans(&markdown.prose.join("\n"));
    let mut found = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index.saturating_add(1);
        for after in line.split("](").skip(1) {
            found.push((number, destination(after).to_owned()));
        }
        if line.starts_with('[')
            && let Some((_, after)) = line.split_once("]: ")
        {
            found.push((number, destination(after.trim_start()).to_owned()));
        }
    }
    found
}

/// Resolves `relative` against `base` without touching the file system, so the
/// separators are right on every platform. `None` if it leaves the repository.
fn resolve(base: &Path, relative: &str) -> Option<PathBuf> {
    // GitHub reads a leading `/` as the root of the repository.
    let mut path = if relative.starts_with('/') {
        PathBuf::from(ROOT)
    } else {
        base.to_path_buf()
    };
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if !path.pop() {
                    return None;
                }
            }
            _ => path.push(part),
        }
    }
    path.starts_with(ROOT).then_some(path)
}

/// Why the link `to` of `file` is broken, if it is.
fn broken(file: &Path, to: &str) -> anyhow::Result<Option<&'static str>> {
    if ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| to.starts_with(scheme))
    {
        return Ok(None);
    }
    let (path, anchor) = to.split_once('#').unwrap_or((to, ""));
    let target = if path.is_empty() {
        file.to_path_buf()
    } else {
        let base = file.parent().context("file without a directory")?;
        match resolve(base, path) {
            Some(target) if target.exists() => target,
            _ => return Ok(Some("no such file")),
        }
    };
    // Anchors in other files, such as `#L10` in a source file, are not checked.
    if anchor.is_empty() || target.extension() != Some(OsStr::new("md")) {
        return Ok(None);
    }
    let text = fs::read_to_string(&target)?;
    Ok((!anchors(&text).contains(anchor)).then_some("no such heading"))
}

#[test]
fn links_and_anchors_resolve() -> anyhow::Result<()> {
    let mut report = String::new();
    let mut checked: usize = 0;
    for file in repo_markdown()? {
        let text = fs::read_to_string(&file)?;
        let markdown = parse_markdown(&text);
        let name = short_name(&file);
        // An unclosed block would hide the rest of the file from this test.
        for block in markdown.blocks.iter().filter(|b| !b.closed) {
            writeln!(report, "{name}:{}: code block is not closed", block.line)?;
        }
        for (line, to) in links(&markdown) {
            checked = checked.saturating_add(1);
            if let Some(reason) = broken(&file, &to)? {
                writeln!(report, "{name}:{line}: broken link `{to}`: {reason}")?;
            }
        }
    }
    ensure!(report.is_empty(), "\n{report}");
    ensure!(checked > 50, "only {checked} links found");
    Ok(())
}

#[test]
fn anchors_and_links_are_read_like_github() -> anyhow::Result<()> {
    let text = "# The `a_b` file (`<db>-wal`), 2.0!\n## Twice\n## Twice\n\
                ```\n# not a heading\n[no](code.md)\n```\n\
                `[no](span.md)` `a span\nover [no](lines.md)` [yes](a(1).md \"title\")\n\
                ![yes](<b c.md>)\n[ref]: d.md\n";
    let found = anchors(text);
    let want = ["the-a_b-file-db-wal-20", "twice", "twice-1"];
    ensure!(
        found.len() == want.len() && want.iter().all(|a| found.contains(*a)),
        "{found:?}"
    );
    let found = links(&parse_markdown(text));
    let want = [(9, "a(1).md"), (10, "b c.md"), (11, "d.md")];
    ensure!(
        found.iter().map(|(n, to)| (*n, to.as_str())).eq(want),
        "{found:?}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Transcripts
// ---------------------------------------------------------------------------

/// One command of a `ceiba` block and the output the document shows.
struct Step {
    line: usize,
    command: String,
    expected: String,
}

/// The commands of all the `ceiba` blocks of a document, in order.
fn steps(name: &str, text: &str) -> anyhow::Result<Vec<Step>> {
    let mut steps: Vec<Step> = Vec::new();
    for block in parse_markdown(text).blocks {
        if block.info != "ceiba" {
            continue;
        }
        ensure!(
            block.closed,
            "{name}:{}: `ceiba` block is not closed",
            block.line
        );
        let first = steps.len();
        let mut line = block.line;
        for content in block.body {
            line = line.saturating_add(1);
            if let Some(command) = content.strip_prefix("$ ") {
                steps.push(Step {
                    line,
                    command: command.to_owned(),
                    expected: String::new(),
                });
                continue;
            }
            // Output before a command must not join the previous block.
            let step = steps
                .get_mut(first..)
                .and_then(<[Step]>::last_mut)
                .with_context(|| format!("{name}:{line}: output before any `$ ` command"))?;
            step.expected.push_str(content);
            step.expected.push('\n');
        }
        ensure!(
            steps.len() > first,
            "{name}:{}: `ceiba` block has no command",
            block.line
        );
    }
    Ok(steps)
}

/// The output as a document shows it.
fn shown(output: &str) -> String {
    let mut text = String::new();
    scan_uuids(&output.replace("\r\n", "\n"), |token| match token {
        Ok(_) => text.push_str("<uuid>"),
        Err(c) => text.push(c),
    });
    text
}

/// Runs the `ceiba` blocks of a document on a new database. Returns the number
/// of commands run; fails at the first command whose output differs.
fn run_transcript(name: &str, text: &str) -> anyhow::Result<usize> {
    let steps = steps(name, text)?;
    if steps.is_empty() {
        return Ok(0);
    }
    // `session` is declared last, so the process ends before the files go.
    let dir = tempfile::tempdir()?;
    let errors = dir.path().join("stderr");
    let mut repl = Command::new(env!("CARGO_BIN_EXE_ceiba-repl"));
    repl.arg(dir.path().join("docs.db"));
    let mut session = Session::spawn(repl, Stdio::from(fs::File::create(&errors)?))?;
    session.read_to_prompt()?;
    let mut last_id = None;
    for (index, step) in steps.iter().enumerate() {
        let at = format!("{name}:{}: `{}`", step.line, step.command);
        let mut command = step.command.clone();
        if command.contains("<uuid>") {
            let id = last_id
                .as_deref()
                .with_context(|| format!("{at}: no id was printed yet"))?;
            command = command.replace("<uuid>", id);
        }
        // UUID v7 ids of the same millisecond are not ordered: wait for the
        // clock to tick so scan order is insertion order.
        std::thread::sleep(Duration::from_millis(2));
        session.send(&command)?;
        let output = if command.trim() == "exit" {
            ensure!(
                index.saturating_add(1) == steps.len(),
                "{at}: `exit` must be the last command"
            );
            break;
        } else {
            session.read_to_prompt().with_context(|| at.clone())?
        };
        let output = output.strip_suffix("$ ").context("no prompt")?;
        let stderr = fs::read_to_string(&errors)?;
        ensure!(stderr.is_empty(), "{at}: wrote to stderr:\n{stderr}");
        if let Some(id) = last_uuid(output) {
            last_id = Some(id);
        }
        let actual = shown(output);
        if actual != step.expected {
            bail!(
                "{at}\n--- expected ---\n{}--- actual ---\n{actual}--- end ---",
                step.expected
            );
        }
    }
    // What is printed at the end of the input belongs to `exit`, if there is one.
    let rest = shown(&session.finish()?);
    let expected = steps
        .last()
        .filter(|step| step.command.trim() == "exit")
        .map_or("", |step| step.expected.as_str());
    ensure!(
        rest == expected,
        "{name}: at the end of the session\n--- expected ---\n{expected}--- actual ---\n{rest}--- end ---"
    );
    Ok(steps.len())
}

#[test]
fn ceiba_blocks_match_the_repl() -> anyhow::Result<()> {
    let mut report = String::new();
    for file in repo_markdown()? {
        let text = fs::read_to_string(&file)?;
        if let Err(error) = run_transcript(&short_name(&file), &text) {
            writeln!(report, "{error:#}")?;
        }
    }
    ensure!(report.is_empty(), "\n{report}");
    Ok(())
}

#[test]
fn transcript_runner_accepts_a_true_session() -> anyhow::Result<()> {
    let text = r#"# Session

```ceiba
$ create-model users
OK
$ insert users {"name":"ada"}
<uuid>
$ insert users {"name":"grace"}
<uuid>
```

A later block uses the same database. `<uuid>` is the last id printed.

- In a list:

  ```ceiba
  $ find users <uuid>
  {"_id":{"$uuid":"<uuid>"},"name":"grace"}
  $ scan users
  <uuid> : {"_id":{"$uuid":"<uuid>"},"name":"ada"}
  <uuid> : {"_id":{"$uuid":"<uuid>"},"name":"grace"}
  $ find nope <uuid>
  Catalog error: Model not found
  $ begin
  OK
  $ exit
  transaction aborted
  ```
"#;
    let run = run_transcript("ok.md", text)?;
    ensure!(run == 8, "ran {run} commands");
    Ok(())
}

/// Checks that `run_transcript` fails and that the message has `parts`.
fn fails_with(text: &str, parts: &[&str]) -> anyhow::Result<()> {
    let Err(error) = run_transcript("bad.md", text) else {
        bail!("accepted:\n{text}");
    };
    let message = format!("{error:#}");
    for part in parts {
        ensure!(message.contains(part), "no {part:?} in:\n{message}");
    }
    Ok(())
}

#[test]
fn transcript_runner_rejects_wrong_output() -> anyhow::Result<()> {
    fails_with(
        "```ceiba\n$ create-model m\nDone\n```\n",
        &[
            "bad.md:2: `create-model m`",
            "--- expected ---\nDone\n",
            "--- actual ---\nOK\n",
        ],
    )?;
    // A missing line, then an extra one.
    let seed = "```ceiba\n$ create-model a\nOK\n$ create-model b\nOK\n$ models\n";
    fails_with(
        &format!("{seed}a\n```\n"),
        &["bad.md:6: `models`", "--- actual ---\na\nb\n"],
    )?;
    fails_with(
        &format!("{seed}a\nb\nc\n```\n"),
        &["--- expected ---\na\nb\nc\n"],
    )?;
    // `clap` writes syntax errors to stderr: an empty output must not pass.
    fails_with("```ceiba\n$ modles\n```\n", &["wrote to stderr", "modles"])?;
    fails_with(
        "```ceiba\n$ create-model m\nOK\n$ begin\nOK\n```\n",
        &["at the end of the session", "transaction aborted"],
    )
}

#[test]
fn transcript_runner_rejects_malformed_blocks() -> anyhow::Result<()> {
    fails_with(
        "text\n\n```ceiba\n$ models\n",
        &["bad.md:3: `ceiba` block is not closed"],
    )?;
    fails_with(
        "```ceiba\n$ models\n```\n```ceiba\nOK\n$ models\n```\n",
        &["bad.md:5: output before any `$ ` command"],
    )?;
    fails_with(
        "```ceiba\n$ models\n```\n\n```ceiba\n```\n",
        &["bad.md:5: `ceiba` block has no command"],
    )?;
    fails_with(
        "```ceiba\n$ find m <uuid>\n```\n",
        &["no id was printed yet"],
    )
}

// ---------------------------------------------------------------------------
// The wire guide
// ---------------------------------------------------------------------------

/// The cells of the rows of every table in `section` whose first column is
/// `first_column`.
fn table_rows<'a>(text: &'a str, section: &str, first_column: &str) -> Vec<Vec<&'a str>> {
    let mut rows = Vec::new();
    let mut in_section = false;
    let mut in_table = false;
    for line in parse_markdown(text).prose {
        if let Some(title) = line.strip_prefix("## ") {
            in_section = title.trim() == section;
        }
        let Some(row) = line.strip_prefix('|') else {
            in_table = false;
            continue;
        };
        let cells: Vec<&str> = row
            .trim_end()
            .trim_end_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        if !in_table {
            in_table = in_section && cells.first() == Some(&first_column);
        } else if !cells.iter().all(|c| c.chars().all(|c| "-: ".contains(c))) {
            rows.push(cells);
        }
    }
    rows
}

/// Reports every key that only one side has, or that the sides disagree on.
fn compare<K: Ord + std::fmt::Display, V: PartialEq + std::fmt::Debug>(
    file: &str,
    what: &str,
    guide: &BTreeMap<K, V>,
    code: &BTreeMap<K, V>,
) -> anyhow::Result<()> {
    let mut report = String::new();
    for (key, value) in guide {
        match code.get(key) {
            None => writeln!(
                report,
                "{what} {key}: {value:?} is in the guide, not in the code"
            )?,
            Some(other) if other != value => writeln!(
                report,
                "{what} {key}: the guide says {value:?}, the code says {other:?}"
            )?,
            Some(_) => {}
        }
    }
    for (key, value) in code {
        if !guide.contains_key(key) {
            writeln!(
                report,
                "{what} {key}: {value:?} is in the code, not in the guide"
            )?;
        }
    }
    ensure!(report.is_empty(), "\n{file}:\n{report}");
    Ok(())
}

fn wire_guide() -> anyhow::Result<String> {
    Ok(fs::read_to_string(Path::new(ROOT).join(WIRE_GUIDE))?)
}

#[test]
fn wire_guide_error_codes_match() -> anyhow::Result<()> {
    let text = wire_guide()?;
    let mut guide = BTreeMap::new();
    for row in table_rows(&text, "Errors and txn_state", "Code") {
        let [code, name, retryable, ..] = row.as_slice() else {
            bail!("short error row: {row:?}");
        };
        let code: u16 = code.parse().with_context(|| format!("code in {row:?}"))?;
        let retryable = match retryable.trim_matches('*') {
            "yes" => true,
            "no" => false,
            other => bail!("error {code}: retryable is {other:?}, not yes or no"),
        };
        ensure!(
            guide
                .insert(code, ((*name).to_owned(), retryable))
                .is_none(),
            "error {code} is listed twice"
        );
    }
    let code = ErrorCode::ALL
        .iter()
        .map(|c| (c.to_u16(), (format!("{c:?}"), c.retryable())))
        .collect();
    compare(WIRE_GUIDE, "error (name, retryable)", &guide, &code)
}

/// `FIND_BY_ID` is `FindById` in the guide.
fn camel_case(constant: &str) -> String {
    let mut out = String::new();
    for word in constant.split('_') {
        let mut chars = word.chars();
        out.extend(chars.next());
        out.push_str(&chars.as_str().to_ascii_lowercase());
    }
    out
}

fn hex_byte(text: &str) -> anyhow::Result<u8> {
    let digits = text
        .strip_prefix("0x")
        .with_context(|| format!("{text:?} is not a hex byte"))?;
    Ok(u8::from_str_radix(digits, 16)?)
}

/// An opcode as the guide writes it.
fn hex(opcode: u8) -> String {
    format!("0x{opcode:02X}")
}

/// The `u8` constants of `pub mod <module>` in `source`, by value.
fn constants(source: &str, module: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let header = format!("pub mod {module} {{");
    let mut lines = source.lines();
    ensure!(lines.any(|l| l == header), "no `{header}` in the source");
    let mut found = BTreeMap::new();
    // The module ends at the first brace without indentation.
    for line in lines.take_while(|l| *l != "}") {
        let line = line.trim();
        if line.starts_with("//") || line.is_empty() {
            continue;
        }
        // Anything else is unexpected: do not skip what cannot be read.
        let (name, value) = line
            .strip_prefix("pub const ")
            .and_then(|l| l.strip_suffix(';'))
            .and_then(|l| l.split_once(": u8 = "))
            .with_context(|| format!("unexpected line in `{module}`: {line}"))?;
        ensure!(
            found
                .insert(hex(hex_byte(value)?), camel_case(name))
                .is_none(),
            "two constants of `{module}` are {value}"
        );
    }
    Ok(found)
}

#[test]
fn wire_guide_opcodes_match() -> anyhow::Result<()> {
    let text = wire_guide()?;
    let sources = [
        (
            "Requests",
            "opcode",
            include_str!("../src/protocol/request.rs"),
            20,
        ),
        (
            "Replies",
            "response_opcode",
            include_str!("../src/protocol/response.rs"),
            10,
        ),
    ];
    for (section, module, source, at_least) in sources {
        // A Windows checkout could have `\r\n`: `lines` removes both.
        let code = constants(source, module)?;
        ensure!(
            code.len() >= at_least,
            "only {} constants read from `{module}`",
            code.len()
        );
        let mut guide = BTreeMap::new();
        for row in table_rows(&text, section, "Opcode") {
            let [opcode, name, ..] = row.as_slice() else {
                bail!("short opcode row: {row:?}");
            };
            let opcode = hex(hex_byte(opcode.trim_matches('`'))?);
            ensure!(
                guide.insert(opcode.clone(), (*name).to_owned()).is_none(),
                "{section}: opcode {opcode} is listed twice"
            );
        }
        compare(WIRE_GUIDE, &format!("{section} opcode"), &guide, &code)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The reference
// ---------------------------------------------------------------------------

fn reference() -> anyhow::Result<String> {
    Ok(fs::read_to_string(Path::new(ROOT).join(REFERENCE))?)
}

/// The value of every flag: `compare` checks the names only.
const FLAG: &str = "a flag";

/// The long flags that `--help` lists for a binary. Only the option lines are
/// read: a description may name a flag too.
fn help_flags(binary: &str) -> anyhow::Result<BTreeMap<String, &'static str>> {
    let output = Command::new(binary).arg("--help").output()?;
    ensure!(output.status.success(), "{binary} --help failed");
    let help = String::from_utf8(output.stdout)?;
    let flags: BTreeMap<String, &str> = help
        .lines()
        .filter_map(|line| {
            // `clap` writes `  -h, --help` or `      --db <DB>`.
            line.strip_prefix("      --").or_else(|| {
                line.strip_prefix("  -")
                    .and_then(|short| short.split_once(", --"))
                    .map(|(_, long)| long)
            })
        })
        .filter_map(|rest| rest.split_whitespace().next())
        .map(|name| (format!("--{name}"), FLAG))
        .collect();
    ensure!(!flags.is_empty(), "no flags in:\n{help}");
    Ok(flags)
}

#[test]
fn reference_options_match_the_help() -> anyhow::Result<()> {
    let text = reference()?;
    let binaries = [
        ("ceiba-server", env!("CARGO_BIN_EXE_ceiba-server")),
        ("ceiba-client", env!("CARGO_BIN_EXE_ceiba-client")),
        ("ceiba-repl", env!("CARGO_BIN_EXE_ceiba-repl")),
    ];
    for (section, binary) in binaries {
        let mut listed = BTreeMap::new();
        for row in table_rows(&text, section, "Option") {
            let cell = row.first().copied().unwrap_or_default();
            // A positional argument has no `--`.
            let Some(flag) = cell
                .split(['`', ' ', ','])
                .find(|word| word.starts_with("--"))
            else {
                continue;
            };
            ensure!(
                listed.insert(flag.to_owned(), FLAG).is_none(),
                "{section}: {flag} is listed twice"
            );
        }
        compare(
            REFERENCE,
            &format!("{section} option"),
            &listed,
            &help_flags(binary)?,
        )?;
    }
    Ok(())
}

/// `10000` is `10,000` in the reference.
fn thousands(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && digits.len().saturating_sub(index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A size in MiB if it is a whole number of them, else in bytes.
fn size(bytes: usize) -> String {
    const MIB: usize = 1024 * 1024;
    if bytes.is_multiple_of(MIB) {
        format!("{} MiB", thousands(bytes / MIB))
    } else {
        format!("{} bytes", thousands(bytes))
    }
}

#[test]
fn reference_limits_match() -> anyhow::Result<()> {
    // The constants of these limits are private.
    const NOT_CHECKED: [&str; 2] = ["Buffer pool", "Automatic checkpoint"];
    let text = reference()?;
    let mut listed = BTreeMap::new();
    for row in table_rows(&text, "Limits", "Limit") {
        let [limit, value, ..] = row.as_slice() else {
            bail!("short limit row: {row:?}");
        };
        if NOT_CHECKED.contains(limit) {
            continue;
        }
        ensure!(
            listed.insert(*limit, (*value).to_owned()).is_none(),
            "limit {limit} is listed twice"
        );
    }
    let code = BTreeMap::from([
        ("Document size", size(MAX_DOCUMENT_SIZE)),
        ("Nesting depth", thousands(MAX_DEPTH)),
        ("Model name", format!("{} bytes", thousands(MAX_NAME_LEN))),
        ("Indexes per model", thousands(MAX_INDEXES)),
        ("Fields per index", thousands(MAX_INDEX_FIELDS)),
        (
            "Index key",
            format!("{} bytes", thousands(max_key_len(PageSize::default()))),
        ),
        ("Path segments", thousands(MAX_PATH_SEGMENTS)),
        ("Filter clauses", thousands(MAX_FILTER_CLAUSES)),
        ("Values in `$in` or `$nin`", thousands(MAX_IN_LEN)),
        ("Projection paths", thousands(MAX_PROJECTION_PATHS)),
        ("Update paths", thousands(MAX_UPDATE_PATHS)),
        ("Pipeline stages", thousands(MAX_PIPELINE_STAGES)),
        ("Sort keys", thousands(MAX_SORT_KEYS)),
        ("Outputs in `$group`", thousands(MAX_GROUP_FIELDS)),
        ("Memory per `$sort` or `$group`", size(MAX_STAGE_BYTES)),
    ]);
    compare(REFERENCE, "limit", &listed, &code)
}
