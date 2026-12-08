use super::{emit_read_only_audit_json, run_session_source};
use crate::providers::codex;
use serde::Serialize;
use std::collections::HashSet;

const IDS: &str = "--indexed-ids-only";
const UNIQUE: &str = "--require-unique-listed-id";
const LIST: &str = "--list-sessions";

fn parse(args: &[String]) -> Option<()> {
    let mut seen = HashSet::new();
    let mut provider = None;
    let mut arguments = args.iter().skip(1);
    while let Some(argument) = arguments.next() {
        let (name, inline) = argument
            .split_once('=')
            .map_or((argument.as_str(), None), |(key, value)| (key, Some(value)));
        if !seen.insert(name) {
            return None;
        }
        match name {
            LIST | IDS if inline.is_none() => {}
            "--provider" | "--format" | "--output" => {
                let value = inline.or_else(|| arguments.next().map(String::as_str))?;
                if value.is_empty()
                    || value.len() > 32_768
                    || value.chars().any(char::is_control)
                    || (inline.is_none() && value.starts_with("--"))
                {
                    return None;
                }
                match name {
                    "--provider" => provider = Some(value),
                    "--format" if value == "json" => {}
                    "--output" => {}
                    _ => return None,
                }
            }
            _ => return None,
        }
    }
    (provider == Some("codex") && seen.contains(LIST) && seen.contains(IDS)).then_some(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    schema_version: u32,
    kind: &'static str,
    provider: &'static str,
    ids: Vec<String>,
}

pub fn run_if_requested(args: &[String]) -> Option<i32> {
    if args
        .iter()
        .skip(1)
        .any(|arg| arg.split('=').next() == Some(UNIQUE))
    {
        return Some(run_session_source(args));
    }
    if !args
        .iter()
        .skip(1)
        .any(|arg| arg.split('=').next() == Some(IDS))
    {
        return None;
    }
    if parse(args).is_none() {
        eprintln!("Usage: --list-sessions --provider codex --indexed-ids-only [--format json] [--output <new-file>]");
        return Some(2);
    }
    Some(emit_read_only_audit_json(
        args,
        &Envelope {
            schema_version: 1,
            kind: "indexed-session-ids",
            provider: "codex",
            ids: codex::indexed_session_ids(),
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_ids_options_are_strict_and_separate_from_ordinary_commands() {
        let as_args = |line: &str| {
            line.split_whitespace()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse(&as_args(
                "viewer --provider=codex --format=json --list-sessions --indexed-ids-only"
            )),
            Some(())
        );
        for suffix in [
            "--output",
            "--output=file --output other",
            "--project dir",
            "--provider codex",
            "--require-unique-listed-id",
            "--list-sessions",
            "--indexed-ids-only=true",
            "--format yaml",
        ] {
            assert_eq!(
                run_if_requested(&as_args(&format!(
                    "viewer --list-sessions --indexed-ids-only --provider codex {suffix}"
                ))),
                Some(2)
            );
        }
        for line in [
            "viewer --indexed-ids-only",
            "viewer --list-sessions --indexed-ids-only --provider claude",
            "viewer --session-metadata prefix --provider codex --require-unique-listed-id",
            "viewer --hide-session id --indexed-ids-only",
        ] {
            assert_eq!(run_if_requested(&as_args(line)), Some(2));
        }
        assert_eq!(
            run_if_requested(&as_args("viewer --list-sessions --provider codex")),
            None
        );
    }
}
