//! teaching a model to call a tool correctly.
//!
//! a tool call that fails is a turn spent, so the failure has to carry the correction with
//! it: what the tool expects, which name was probably meant, and what to write instead. a
//! bare "bad arguments" costs a round trip and teaches nothing.
//!
//! the rules here are deliberately conservative. a near-miss argument name is *applied* and
//! reported, because a typo has one obvious reading and refusing it wastes a turn. anything
//! ambiguous is refused with the alternatives named, because guessing wrong costs more than
//! asking.

use std::fmt::Write as _;

use serde_json::{Map, Value};

use crate::llm::ToolSpec;

/// how far a name may be from the one the tool declares and still be offered as a guess.
///
/// scaled to the word: a two-letter slip in `offset` is a typo, in `line` it is a different
/// word.
fn tolerance(word: &str) -> usize {
    (word.chars().count() / 3).clamp(1, 3)
}

/// the argument a model most likely meant, when its vocabulary does not match ours.
///
/// models reach for the words of the domain rather than the words of the schema. the table
/// is short on purpose: an entry earns its place by being the obvious reading, never a
/// stretch.
const SYNONYMS: &[(&str, &str)] = &[
    ("body", "content"),
    ("cmd", "command"),
    ("contents", "content"),
    ("dir", "path"),
    ("directory", "path"),
    ("file", "path"),
    ("filename", "path"),
    ("filepath", "path"),
    ("from", "offset"),
    ("lines", "limit"),
    ("needle", "pattern"),
    ("query", "pattern"),
    ("regex", "pattern"),
    ("shell", "command"),
    ("start", "offset"),
    ("text", "content"),
];

/// the arguments a call was accepted with, plus the corrections that were applied so the
/// model can see what it should have written.
pub struct Checked {
    /// the arguments as they were accepted, with any corrections applied.
    pub args: Value,
    /// what the model should have written, one line per correction.
    pub notes: Vec<String>,
}

/// a one-line signature of the tool, rendered from its own schema.
///
/// the model already has the schema; what it does not have is a compact reminder in the
/// failure. this is that reminder.
#[must_use]
pub fn usage(spec: &ToolSpec) -> String {
    let required: Vec<&str> = spec
        .parameters
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(properties) = spec.parameters.get("properties").and_then(Value::as_object) else {
        return format!("{}(..)", spec.name);
    };
    let mut names: Vec<&String> = properties.keys().collect();
    names.sort();
    let mut parts = Vec::with_capacity(names.len());
    for name in names {
        let kind = properties[name]
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("any");
        let mark = if required.contains(&name.as_str()) {
            ""
        } else {
            "?"
        };
        parts.push(format!("{name}{mark}: {kind}"));
    }
    format!("{}({})", spec.name, parts.join(", "))
}

/// the message for a name that is not a tool.
///
/// a model that invented a tool name is usually one letter or one word away from the right
/// one, and the full list is the second thing it needs.
#[must_use]
pub fn unknown_tool(name: &str, specs: &[ToolSpec]) -> String {
    let mut message = format!("unknown tool: {name}");
    if let Some(near) = nearest(name, specs.iter().map(|spec| spec.name.as_str())) {
        let _ = write!(message, "\ndid you mean `{near}`?");
    }
    let mut names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
    names.sort_unstable();
    let _ = write!(message, "\nthe tools are: {}", names.join(", "));
    message
}

/// checks a call against the tool's own schema.
///
/// # Errors
///
/// Returns the correction to hand back: an unknown argument that could not be guessed, a
/// missing required one, a value of the wrong type, or an enum value that is not offered.
pub fn check(spec: &ToolSpec, raw: &str) -> Result<Checked, String> {
    let value = if raw.trim().is_empty() {
        Value::Object(Map::new())
    } else {
        serde_json::from_str(raw).map_err(|e| {
            format!(
                "arguments are not valid JSON: {e}\n\nexpected: {}",
                usage(spec)
            )
        })?
    };
    let Value::Object(mut args) = value else {
        return Err(format!(
            "arguments must be a JSON object, not {}.\n\nexpected: {}",
            kind_of(&value),
            usage(spec)
        ));
    };
    let mut notes = Vec::new();
    rename_unknown(spec, &mut args, &mut notes)?;
    require_present(spec, &args)?;
    check_values(spec, &args)?;
    Ok(Checked {
        args: Value::Object(args),
        notes,
    })
}

/// the declared arguments of a tool, as (name, schema).
fn declared(spec: &ToolSpec) -> Vec<(&str, &Value)> {
    spec.parameters
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            properties
                .iter()
                .map(|(name, schema)| (name.as_str(), schema))
                .collect()
        })
        .unwrap_or_default()
}

/// what a model meant by a name it invented, if the reading is unambiguous.
fn guess<'a>(spec: &'a ToolSpec, key: &str) -> Option<&'a str> {
    let names = declared(spec);
    let lower = key.to_ascii_lowercase();
    // a word of the domain first: it is the reading, not a spelling of it.
    if let Some((_, target)) = SYNONYMS.iter().find(|(alias, _)| *alias == lower) {
        if names.iter().any(|(name, _)| name == target) {
            return Some(target);
        }
    }
    nearest(key, names.into_iter().map(|(name, _)| name))
}

/// renames arguments the tool does not declare when the intent is obvious.
fn rename_unknown(
    spec: &ToolSpec,
    args: &mut Map<String, Value>,
    notes: &mut Vec<String>,
) -> Result<(), String> {
    let known: Vec<&str> = declared(spec).into_iter().map(|(name, _)| name).collect();
    let mut renames: Vec<(String, &str)> = Vec::new();
    for key in args.keys() {
        if known.contains(&key.as_str()) {
            continue;
        }
        let Some(target) = guess(spec, key) else {
            let mut message = format!("unknown argument `{key}` for `{}`", spec.name);
            if let Some(near) = nearest(key, known.iter().copied()) {
                let _ = write!(message, "\ndid you mean `{near}`?");
            }
            let _ = write!(
                message,
                "\n\nthe arguments are: {}\n\nexpected: {}",
                known.join(", "),
                usage(spec)
            );
            return Err(message);
        };
        // a guess that collides with an argument already given is not a guess.
        if args.contains_key(target) {
            return Err(format!(
                "argument `{key}` was meant as `{target}`, which was also given.\n\nexpected: {}",
                usage(spec)
            ));
        }
        renames.push((key.clone(), target));
    }
    for (from, to) in renames {
        if let Some(value) = args.remove(&from) {
            args.insert(to.to_owned(), value);
            notes.push(format!("read `{from}` as `{to}`"));
        }
    }
    Ok(())
}

/// names the arguments that are required and missing.
fn require_present(spec: &ToolSpec, args: &Map<String, Value>) -> Result<(), String> {
    let required: Vec<&str> = spec
        .parameters
        .get("required")
        .and_then(Value::as_array)
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let missing: Vec<&str> = required
        .into_iter()
        .filter(|name| !args.contains_key(*name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut message = format!("missing argument: {}", missing.join(", "));
    // a required argument is the one a model most often spells differently.
    if missing.len() == 1 {
        if let Some(near) = nearest(missing[0], args.keys().map(String::as_str)) {
            let _ = write!(message, "\ndid you mean `{near}`?");
        }
    }
    let _ = write!(message, "\n\nexpected: {}", usage(spec));
    Err(message)
}

/// checks each given value against the type and values the schema declares.
fn check_values(spec: &ToolSpec, args: &Map<String, Value>) -> Result<(), String> {
    for (name, schema) in declared(spec) {
        let Some(value) = args.get(name) else {
            continue;
        };
        if let Some(expected) = schema.get("type").and_then(Value::as_str) {
            if !has_type(value, expected) {
                return Err(format!(
                    "`{name}` must be {expected}, not {}.\n\nexpected: {}",
                    kind_of(value),
                    usage(spec)
                ));
            }
        }
        let choices: Vec<&str> = schema
            .get("enum")
            .and_then(Value::as_array)
            .map(|values| values.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        if choices.is_empty() {
            continue;
        }
        let Some(given) = value.as_str() else {
            continue;
        };
        if choices.contains(&given) {
            continue;
        }
        let mut message = format!(
            "`{name}` is {given:?}, which is not one of: {}",
            choices.join(", ")
        );
        if let Some(near) = nearest(given, choices.iter().copied()) {
            let _ = write!(message, "\ndid you mean `{near}`?");
        }
        return Err(message);
    }
    Ok(())
}

/// whether a value is the JSON type the schema names.
fn has_type(value: &Value, expected: &str) -> bool {
    match expected {
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "integer" => value.as_u64().is_some() || value.as_i64().is_some(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "null" => value.is_null(),
        _ => true,
    }
}

/// what a value is, in the words of the schema.
const fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// the closest of the candidates, when it is close enough to be worth naming.
///
/// a suggestion that is further away than a typo is worse than none: it sends the model
/// after the wrong word.
#[must_use]
pub fn nearest<'a>(candidate: &str, options: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let lower = candidate.to_ascii_lowercase();
    let mut best: Option<(&str, usize)> = None;
    for option in options {
        let distance = distance(&lower, &option.to_ascii_lowercase());
        if distance > tolerance(option) {
            continue;
        }
        if best.is_none_or(|(_, closest)| distance < closest) {
            best = Some((option, distance));
        }
    }
    best.map(|(name, _)| name)
}

/// the number of edits between two words, counting a swap of neighbours as one.
///
/// a transposition is the commonest typo and the one plain Levenshtein overcharges for:
/// `raed` is one slip from `read`, not two.
fn distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut table = vec![vec![0_usize; b.len() + 1]; a.len() + 1];
    for (index, row) in table.iter_mut().enumerate() {
        row[0] = index;
    }
    for (index, cell) in table[0].iter_mut().enumerate() {
        *cell = index;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            table[i][j] = (table[i - 1][j] + 1)
                .min(table[i][j - 1] + 1)
                .min(table[i - 1][j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                table[i][j] = table[i][j].min(table[i - 2][j - 2] + 1);
            }
        }
    }
    table[a.len()][b.len()]
}
