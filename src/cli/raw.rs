//! Raw-line helpers: they split a command line without shell quoting, so JSON
//! arguments keep their spaces and quotes.

use super::CliError;

/// Splits the first whitespace-delimited word off `text`.
pub(super) fn take_word(text: &str) -> Option<(&str, &str)> {
    let (word, rest) = text.trim_start().split_once(char::is_whitespace)?;
    Some((word, rest.trim()))
}

/// Strips the command word from `line`, if `line` is that command.
pub(super) fn after_command<'l>(line: &'l str, command: &str) -> Option<&'l str> {
    line.strip_prefix(command)
        .filter(|r| r.starts_with(char::is_whitespace))
}

/// Splits `command <word> <json>` without shell quoting, so the JSON keeps
/// its spaces and quotes. Returns `None` if the line is not that command, has
/// no word, or the rest does not start with `{`; the caller then falls back
/// to the quoted syntax.
pub(super) fn raw_args<'l>(line: &'l str, command: &str) -> Option<(&'l str, &'l str)> {
    raw_args_open(line, command, '{')
}

/// [`raw_args`] where the raw text starts with `open` (`[` for a pipeline).
pub(super) fn raw_args_open<'l>(
    line: &'l str,
    command: &str,
    open: char,
) -> Option<(&'l str, &'l str)> {
    let (word, json) = take_word(after_command(line, command)?)?;
    json.starts_with(open).then_some((word, json))
}

/// Like [`raw_args`] for `command <word> <word> <json>`.
pub(super) fn raw_args2<'l>(line: &'l str, command: &str) -> Option<(&'l str, &'l str, &'l str)> {
    let (first, rest) = take_word(after_command(line, command)?)?;
    let (second, json) = take_word(rest)?;
    json.starts_with('{').then_some((first, second, json))
}

/// Splits up to two leading JSON objects off `text` (which starts with `{`),
/// so they keep their spaces. Returns them and the remaining text.
pub(super) fn split_json(text: &str) -> Result<([Option<&str>; 2], &str), CliError> {
    let mut stream = serde_json::Deserializer::from_str(text).into_iter::<serde::de::IgnoredAny>();
    let mut found = [None; 2];
    let mut start = 0;
    for slot in &mut found {
        if !text
            .get(start..)
            .is_some_and(|t| t.trim_start().starts_with('{'))
        {
            break;
        }
        match stream.next() {
            Some(Ok(_)) => {
                let end = stream.byte_offset();
                *slot = text.get(start..end).map(str::trim);
                start = end;
            }
            Some(Err(e)) => return Err(CliError::Input(format!("invalid JSON: {e}"))),
            None => break,
        }
    }
    Ok((found, text.get(start..).unwrap_or_default()))
}

/// Splits the text after `aggregate <model>` into the pipeline and an
/// optional trailing `explain` word. A pipeline ends in `]`, so the word
/// cannot be part of it.
pub(super) fn split_explain(rest: &str) -> (&str, bool) {
    let rest = rest.trim_end();
    match rest.strip_suffix("explain") {
        Some(head) if head.ends_with(char::is_whitespace) => (head.trim_end(), true),
        _ => (rest, false),
    }
}
