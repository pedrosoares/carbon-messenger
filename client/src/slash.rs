//! Reading what was typed after "/" in the composer (slash commands).

use std::collections::BTreeMap;

use carbonis_protocol::{CommandDefinition, CommandOption, CommandOptionKind, OptionValue};

/// Split "/name the rest" into the name and the rest. `None` when the text is
/// not shaped like a command (it may be a path, say), so it stays a message.
pub fn split(input: &str) -> Option<(&str, &str)> {
    let text = input.strip_prefix('/')?;
    let (name, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let named = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    named.then_some((name, rest.trim()))
}

/// The command's signature, e.g. `/roll [sides:integer]`.
pub fn usage(command: &CommandDefinition) -> String {
    let mut out = format!("/{}", command.name);
    for option in &command.options {
        let kind = match option.kind {
            CommandOptionKind::String => "text",
            CommandOptionKind::Integer => "number",
            CommandOptionKind::Boolean => "true/false",
        };
        let part = format!("{}:{kind}", option.name);
        if option.required {
            out.push_str(&format!(" {part}"));
        } else {
            out.push_str(&format!(" [{part}]"));
        }
    }
    out
}

/// Read the options out of the text after the command name. Each is written as
/// `name:value`, a value running up to the next option. A command with a single
/// option also takes its value without the name.
pub fn parse_options(
    command: &CommandDefinition,
    rest: &str,
) -> Result<BTreeMap<String, OptionValue>, String> {
    // Where each `name:` that starts a word begins.
    let mut marks: Vec<(usize, &CommandOption)> = Vec::new();
    let mut at_word_start = true;
    for (i, c) in rest.char_indices() {
        if at_word_start {
            let found = command.options.iter().find(|o| {
                rest[i..]
                    .strip_prefix(o.name.as_str())
                    .is_some_and(|after| after.starts_with(':'))
            });
            if let Some(option) = found {
                marks.push((i, option));
            }
        }
        at_word_start = c.is_whitespace();
    }

    let mut given: Vec<(&CommandOption, &str)> = Vec::new();
    let lead = rest[..marks.first().map_or(rest.len(), |m| m.0)].trim();
    if !lead.is_empty() {
        match command.options.as_slice() {
            [only] if marks.is_empty() => given.push((only, lead)),
            _ => return Err(format!("Use: {}", usage(command))),
        }
    }
    for (n, (start, option)) in marks.iter().enumerate() {
        let end = marks.get(n + 1).map_or(rest.len(), |m| m.0);
        let value = rest[start + option.name.len() + 1..end].trim();
        given.push((option, value));
    }

    let mut out = BTreeMap::new();
    for (option, value) in given {
        let parsed = match option.kind {
            CommandOptionKind::String if !value.is_empty() => {
                Some(OptionValue::String(value.to_string()))
            }
            CommandOptionKind::String => None,
            CommandOptionKind::Integer => value.parse().ok().map(OptionValue::Integer),
            CommandOptionKind::Boolean => value.parse().ok().map(OptionValue::Boolean),
        };
        let Some(parsed) = parsed else {
            return Err(format!("Invalid value for {}.", option.name));
        };
        if out.insert(option.name.clone(), parsed).is_some() {
            return Err(format!("{} is given twice.", option.name));
        }
    }
    if let Some(missing) = command
        .options
        .iter()
        .find(|o| o.required && !out.contains_key(&o.name))
    {
        return Err(format!(
            "{} is required. Use: {}",
            missing.name,
            usage(command)
        ));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command(options: &[(&str, CommandOptionKind, bool)]) -> CommandDefinition {
        CommandDefinition {
            name: "c".into(),
            description: "d".into(),
            options: options
                .iter()
                .map(|(name, kind, required)| CommandOption {
                    name: (*name).into(),
                    description: "d".into(),
                    kind: *kind,
                    required: *required,
                })
                .collect(),
        }
    }

    #[test]
    fn only_command_shaped_text_splits() {
        assert_eq!(split("/roll  sides:6 "), Some(("roll", "sides:6")));
        assert_eq!(split("/usr/bin is a path"), None);
        assert_eq!(split("hello"), None);
    }

    #[test]
    fn options_are_read_by_name() {
        let c = command(&[
            ("who", CommandOptionKind::String, true),
            ("times", CommandOptionKind::Integer, false),
        ]);
        let got = parse_options(&c, "times:2 who:Ada de: Lovelace").unwrap();
        assert_eq!(got["times"], OptionValue::Integer(2));
        assert_eq!(got["who"], OptionValue::String("Ada de: Lovelace".into()));
        assert!(parse_options(&c, "times:2").is_err());
        assert!(parse_options(&c, "who:a times:x").is_err());
        assert!(parse_options(&c, "loose words").is_err());
    }

    #[test]
    fn a_single_option_needs_no_name() {
        let c = command(&[("text", CommandOptionKind::String, true)]);
        let got = parse_options(&c, "hi there").unwrap();
        assert_eq!(got["text"], OptionValue::String("hi there".into()));
    }
}
