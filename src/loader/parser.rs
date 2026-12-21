//! Lightweight YAML subset parser, entry flattening, and value conversion.

use crate::config::Value;

use super::expression::resolve_value;
use super::{CompositionWarning, Entry, LoaderError, VarTable, validate_inject_name};

// ---------------------------------------------------------------------------
// Lightweight YAML subset parser (internal).
// ---------------------------------------------------------------------------

/// Recursion budget derived from the input size. A larger document may nest
/// deeper, but the cap keeps pathological input from exhausting the stack.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    max_depth: usize,
}

/// Recursion budget for `!!js` expressions. The cap scales with input length
/// (`8..128`) as a simple approximation of nesting depth; exceeding it returns
/// `TooDeep` (fail-closed, never a stack overflow). A legitimate expression
/// that hits this cap should be reported with its exact input (swarm review
/// R17-PN07).
pub(super) fn limits_for(input: &str) -> Limits {
    Limits {
        max_depth: (input.len() / 64 + 8).min(128),
    }
}

pub(super) fn check_depth(limits: Limits, depth: usize) -> Result<(), LoaderError> {
    if depth > limits.max_depth {
        Err(LoaderError::TooDeep {
            depth,
            max: limits.max_depth,
        })
    } else {
        Ok(())
    }
}

#[derive(Debug)]
struct Line {
    indent: usize,
    text: String,
    /// Original line before comment stripping / indent trimming. Block scalar
    /// bodies use this so relative indentation and bare `#` survive (R3-IV).
    raw: String,
    number: usize,
}

#[derive(Debug, Clone)]
struct Scalar {
    raw: String,
    /// Quoted scalars keep `$name` as a literal string.
    quoted: bool,
    /// Set when the source used the `!!js` tag.
    tagged: bool,
}

#[derive(Debug, Clone)]
enum Node {
    Scalar(Scalar),
    Seq(Vec<Node>),
    Map(Vec<(String, Node)>),
}

impl Node {
    fn null() -> Self {
        Self::Scalar(Scalar {
            raw: String::new(),
            quoted: false,
            tagged: false,
        })
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Scalar(_) => "scalar",
            Self::Seq(_) => "sequence",
            Self::Map(_) => "mapping",
        }
    }

    fn into_map(self) -> Result<Vec<(String, Node)>, LoaderError> {
        match self {
            Self::Map(map) => Ok(map),
            other => Err(LoaderError::Structure(format!(
                "expected a mapping but got {}",
                other.kind()
            ))),
        }
    }

    fn into_seq(self) -> Result<Vec<Node>, LoaderError> {
        match self {
            Self::Seq(seq) => Ok(seq),
            other => Err(LoaderError::Structure(format!(
                "`entries` must be a sequence but got {}",
                other.kind()
            ))),
        }
    }
}

fn tokenize(input: &str) -> Result<Vec<Line>, LoaderError> {
    let mut lines = Vec::new();
    for (index, raw) in input.lines().enumerate() {
        let trimmed_end = strip_comment(raw).trim_end();
        if trimmed_end.trim().is_empty() {
            continue;
        }
        let indent = trimmed_end.len() - trimmed_end.trim_start().len();
        if trimmed_end[..indent].contains('\t') {
            return Err(LoaderError::Syntax {
                line: index + 1,
                message: "tabs are not valid indentation".to_string(),
            });
        }
        lines.push(Line {
            indent,
            text: trimmed_end.trim_start().to_string(),
            raw: raw.to_string(),
            number: index + 1,
        });
    }
    Ok(lines)
}

/// Remove a `#` comment that starts at line level or after whitespace,
/// ignoring `#` inside single or double quotes.
fn strip_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut previous_was_space = true;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if !in_double => {
                if in_single && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                    index += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'\\' if in_double && index + 1 < bytes.len() => {
                // Inside double quotes a backslash escapes the next byte;
                // skipping it prevents `\"` from closing the string and a
                // following `#` from being mistaken for a comment.
                index += 2;
                previous_was_space = false;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'#' if !in_single && !in_double && previous_was_space => return &line[..index],
            _ => {}
        }
        previous_was_space = bytes[index].is_ascii_whitespace();
        index += 1;
    }
    line
}

/// Split `key: value` at the first colon outside quotes and flow brackets.
fn split_key_value(text: &str) -> Option<(String, &str)> {
    let bytes = text.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0_i32;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if !in_double => {
                if in_single && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                    index += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'"' if !in_single => in_double = !in_double,
            b'[' | b'{' if !in_single && !in_double => depth = depth.saturating_add(1),
            // An unmatched closing bracket must not drive depth negative;
            // otherwise the depth==0 separator check never fires again and
            // malformed input silently becomes one token (R17-PN06).
            b']' | b'}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            b':' if !in_single && !in_double && depth == 0 => {
                let rest = &bytes[index + 1..];
                if rest.is_empty() || rest[0].is_ascii_whitespace() {
                    let key = text[..index].trim();
                    if key.is_empty() {
                        return None;
                    }
                    return Some((unquote(key).0, text[index + 1..].trim()));
                }
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// Split a flow collection on a separator, respecting quotes and nesting.
fn split_top_level(text: &str, separator: char) -> Vec<String> {
    let bytes = text.as_bytes();
    let separator = separator as u8;
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0_i32;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\'' if !in_double => {
                if in_single && index + 1 < bytes.len() && bytes[index + 1] == b'\'' {
                    index += 2;
                    continue;
                }
                in_single = !in_single;
            }
            b'"' if !in_single => in_double = !in_double,
            b'[' | b'{' if !in_single && !in_double => depth = depth.saturating_add(1),
            // An unmatched closing bracket must not drive depth negative;
            // otherwise the depth==0 separator check never fires again and
            // malformed input silently becomes one token (R17-PN06).
            b']' | b'}' if !in_single && !in_double => depth = depth.saturating_sub(1),
            byte if byte == separator && !in_single && !in_double && depth == 0 => {
                parts.push(text[start..index].trim().to_string());
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    parts.push(text[start..].trim().to_string());
    parts
}

/// Remove quotes and record whether the source was quoted.
fn unquote(text: &str) -> (String, bool) {
    let text = text.trim();
    if text.len() >= 2 && text.starts_with('\'') && text.ends_with('\'') {
        (text[1..text.len() - 1].replace("''", "'"), true)
    } else if text.len() >= 2 && text.starts_with('"') && text.ends_with('"') {
        (unescape_double(&text[1..text.len() - 1]), true)
    } else {
        (text.to_string(), false)
    }
}

fn unescape_double(inner: &str) -> String {
    let mut output = String::new();
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => output.push('\n'),
                Some('t') => output.push('\t'),
                Some('r') => output.push('\r'),
                Some('"') => output.push('"'),
                Some('\\') => output.push('\\'),
                Some(other) => {
                    output.push('\\');
                    output.push(other);
                }
                None => output.push('\\'),
            }
        } else {
            output.push(ch);
        }
    }
    output
}

fn scalar_from_text(text: &str) -> Scalar {
    let (raw, quoted) = unquote(text);
    Scalar {
        raw,
        quoted,
        tagged: false,
    }
}

fn parse_inline(raw: &str, limits: Limits, depth: usize) -> Result<Node, LoaderError> {
    check_depth(limits, depth)?;
    let mut text = raw.trim();
    let mut tagged = false;
    if let Some(rest) = text.strip_prefix("!!js") {
        tagged = true;
        text = rest.trim();
    }

    if text.starts_with('[') && text.ends_with(']') {
        let inner = &text[1..text.len() - 1];
        let mut items = Vec::new();
        for part in split_top_level(inner, ',') {
            if !part.is_empty() {
                items.push(parse_inline(&part, limits, depth + 1)?);
            }
        }
        Ok(Node::Seq(items))
    } else if text.starts_with('{') && text.ends_with('}') {
        let inner = &text[1..text.len() - 1];
        let mut map = Vec::new();
        for part in split_top_level(inner, ',') {
            if part.is_empty() {
                continue;
            }
            let (key, value) = split_key_value(&part).ok_or_else(|| {
                LoaderError::Structure(format!("invalid inline mapping entry `{part}`"))
            })?;
            map.push((key, parse_inline(value, limits, depth + 1)?));
        }
        Ok(Node::Map(map))
    } else {
        let mut scalar = scalar_from_text(text);
        scalar.tagged = tagged;
        Ok(Node::Scalar(scalar))
    }
}

fn parse_node(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    check_depth(limits, depth)?;
    if is_dash(&lines[*index].text) {
        parse_seq(lines, index, indent, limits, depth)
    } else {
        parse_map(lines, index, indent, limits, depth)
    }
}

fn is_dash(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

fn parse_map(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    let mut map = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent && !is_dash(&lines[*index].text) {
        let text = lines[*index].text.clone();
        let (key, raw_value) = split_key_value(&text).ok_or_else(|| LoaderError::Syntax {
            line: lines[*index].number,
            message: format!("expected `key: value` but got `{text}`"),
        })?;
        *index += 1;
        let value = parse_value_after_key(lines, index, indent, raw_value, limits, depth + 1)?;
        map.push((key, value));
    }
    Ok(Node::Map(map))
}

fn parse_seq(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    let mut items = Vec::new();
    while *index < lines.len() && lines[*index].indent == indent && is_dash(&lines[*index].text) {
        let text = lines[*index].text.clone();
        let rest = text[1..].trim_start();
        // The first mapping key starts after `- ` (the dash, its following
        // spaces), not at the dash column. Undercounting makes a nested
        // block look like a sibling and swallows `id` / `plugin` into config.
        let key_indent = indent + text.len() - rest.len();
        *index += 1;

        if rest.is_empty() {
            items.push(parse_nested_or_null(
                lines,
                index,
                indent,
                limits,
                depth + 1,
            )?);
        } else if let Some((key, raw_value)) = split_key_value(rest) {
            // A sequence item can start a mapping on the dash line itself:
            // `- id: greeter` followed by `  plugin: ...`.
            let value =
                parse_value_after_key(lines, index, key_indent, raw_value, limits, depth + 1)?;
            let mut map = vec![(key, value)];
            while *index < lines.len()
                && lines[*index].indent > indent
                && !is_dash(&lines[*index].text)
            {
                let sibling_indent = lines[*index].indent;
                let sibling = lines[*index].text.clone();
                let (key, raw_value) =
                    split_key_value(&sibling).ok_or_else(|| LoaderError::Syntax {
                        line: lines[*index].number,
                        message: format!("expected `key: value` but got `{sibling}`"),
                    })?;
                *index += 1;
                map.push((
                    key,
                    parse_value_after_key(
                        lines,
                        index,
                        sibling_indent,
                        raw_value,
                        limits,
                        depth + 1,
                    )?,
                ));
            }
            items.push(Node::Map(map));
        } else {
            items.push(parse_inline(rest, limits, depth + 1)?);
        }
    }
    Ok(Node::Seq(items))
}

fn parse_nested_or_null(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    if *index < lines.len() && lines[*index].indent > indent {
        let child_indent = lines[*index].indent;
        parse_node(lines, index, child_indent, limits, depth)
    } else {
        Ok(Node::null())
    }
}

fn parse_value_after_key(
    lines: &[Line],
    index: &mut usize,
    indent: usize,
    raw_value: &str,
    limits: Limits,
    depth: usize,
) -> Result<Node, LoaderError> {
    if raw_value.is_empty() {
        return parse_nested_or_null(lines, index, indent, limits, depth);
    }

    // Tagged block scalars: `!!js >-` / `!!js |-` fold the following, more
    // deeply indented lines into a single expression string.
    let (tagged, remaining) = match raw_value.strip_prefix("!!js") {
        Some(rest) => (true, rest.trim()),
        None => (false, raw_value),
    };
    if let Some(indicator) = remaining
        .strip_prefix('>')
        .or_else(|| remaining.strip_prefix('|'))
    {
        let literal = remaining.starts_with('|');
        let chomp = indicator.ends_with('-');
        let mut parts: Vec<String> = Vec::new();
        let mut next = *index + 1;
        let mut base_indent: Option<usize> = None;
        while next < lines.len() && lines[next].indent > indent {
            let line = &lines[next];
            let base = *base_indent.get_or_insert(line.indent);
            let content = line.raw.get(base..).unwrap_or("");
            parts.push(content.to_string());
            next += 1;
        }
        if parts.is_empty() {
            return Err(LoaderError::InvalidExpression {
                path: format!("line {}", lines[*index].number),
                expression: raw_value.to_string(),
                reason: "block scalar has no content lines".to_string(),
            });
        }
        *index = next;
        let text = if literal {
            parts.join("\n")
        } else {
            parts.join(" ")
        };
        let text = if chomp { text } else { format!("{text}\n") };
        return Ok(Node::Scalar(Scalar {
            raw: text,
            quoted: false,
            tagged,
        }));
    }

    parse_inline(raw_value, limits, depth)
}

/// Flatten upstream's nested `insert:` rows into a single entry list.
fn flatten_entry_nodes(node: Node, output: &mut Vec<Node>) -> Result<(), LoaderError> {
    match node {
        Node::Seq(items) => {
            for item in items {
                flatten_entry_nodes(item, output)?;
            }
            Ok(())
        }
        Node::Map(entries) => {
            let mut inserted = Vec::new();
            let mut normal = Vec::new();
            for (key, child) in entries {
                if key == "insert" {
                    inserted.push(child);
                } else {
                    normal.push((key, child));
                }
            }
            for child in inserted {
                flatten_entry_nodes(child, output)?;
            }
            if !normal.is_empty() {
                output.push(Node::Map(normal));
            }
            Ok(())
        }
        other => {
            output.push(other);
            Ok(())
        }
    }
}

fn parse_entry(
    node: Node,
    position: usize,
    vars: &VarTable,
    limits: Limits,
    warnings: &mut Vec<CompositionWarning>,
) -> Result<Entry, LoaderError> {
    let label = format!("entries[{position}]");
    let mut id = None;
    let mut plugin = None;
    let mut config = Value::object();
    let mut disabled = false;
    let mut inject = Vec::new();
    let mut seen_keys = std::collections::BTreeSet::new();

    for (key, node) in node.into_map()? {
        // Warn on repeated entry keys while keeping the established last-wins
        // behaviour (swarm review R3-IV). `plugin`/`name` are distinct keys
        // (aliases), so each is tracked independently.
        if !seen_keys.insert(key.clone()) {
            warnings.push(CompositionWarning {
                entry: label.clone(),
                key: format!("duplicate:{}", key.escape_debug()),
            });
        }
        let path = format!("{label}.{key}");
        match key.as_str() {
            "id" => id = Some(expect_scalar(&node, &path)?),
            // Upstream compositions use `name:` for the plugin package id;
            // `plugin:` is accepted as a compatible alias.
            "plugin" | "name" => plugin = Some(expect_scalar(&node, &path)?),
            "config" => {
                let value = node_to_value(&node);
                let value = if value == Value::Null {
                    Value::object()
                } else {
                    value
                };
                config = resolve_value(value, vars, &path, limits, 1)?;
            }
            "disabled" => {
                let value = resolve_value(node_to_value(&node), vars, &path, limits, 1)?;
                disabled = match value {
                    Value::Bool(flag) => flag,
                    other => {
                        return Err(LoaderError::InvalidDisabled {
                            entry: label.clone(),
                            got: other.type_name(),
                        });
                    }
                };
            }
            "inject" => {
                let Value::Array(items) = node_to_value(&node) else {
                    return Err(LoaderError::Structure(format!(
                        "{path} must be a sequence of strings"
                    )));
                };
                for item in items {
                    let Value::String(name) = item else {
                        return Err(LoaderError::Structure(format!(
                            "{path} must be a sequence of strings"
                        )));
                    };
                    // Reject invalid names at parse time, before they can be
                    // interned into the process-wide pool (R3-IV).
                    validate_inject_name(&name)?;
                    inject.push(name);
                }
            }
            other => {
                // Unknown keys are warnings, not errors: compositions may use
                // forward-compatible fields from newer DSH versions (R1-CF).
                warnings.push(CompositionWarning {
                    entry: label.clone(),
                    key: other.escape_debug().to_string(),
                });
            }
        }
    }

    if !matches!(config, Value::Object(_)) {
        return Err(LoaderError::Structure(format!(
            "{label}.config must be a mapping"
        )));
    }
    let plugin = plugin.ok_or(LoaderError::MissingPlugin { entry: label })?;
    Ok(Entry {
        id: id.unwrap_or_else(|| plugin.clone()),
        plugin,
        config,
        disabled,
        inject,
    })
}

fn expect_scalar(node: &Node, path: &str) -> Result<String, LoaderError> {
    match node {
        Node::Scalar(scalar) => Ok(scalar.raw.clone()),
        other => Err(LoaderError::Structure(format!(
            "{path} must be a scalar but got {}",
            other.kind()
        ))),
    }
}

fn node_to_value(node: &Node) -> Value {
    match node {
        Node::Scalar(scalar) => scalar_to_value(scalar),
        Node::Seq(items) => Value::Array(items.iter().map(node_to_value).collect()),
        Node::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), node_to_value(value)))
                .collect(),
        ),
    }
}

fn scalar_to_value(scalar: &Scalar) -> Value {
    if scalar.tagged {
        // `!!js` marks an expression. `$name` stays a direct reference;
        // `${name}` inside a larger string is interpolated at resolve time.
        return Value::Reference(format!("expr:{}", scalar.raw));
    }
    if let Some(name) = (!scalar.quoted)
        .then(|| reference_name(&scalar.raw))
        .flatten()
    {
        return Value::Reference(name.to_string());
    }
    match scalar.raw.as_str() {
        "true" | "True" | "TRUE" => Value::Bool(true),
        "false" | "False" | "FALSE" => Value::Bool(false),
        "null" | "Null" | "NULL" | "~" | "" => Value::Null,
        raw => {
            if let Ok(number) = raw.parse::<i64>() {
                Value::Integer(number)
            } else if let Ok(number) = raw.parse::<f64>() {
                Value::Number(number)
            } else {
                Value::String(raw.to_string())
            }
        }
    }
}

/// `$name` in unquoted or `!!js`-tagged scalars is a variable reference.
pub(super) fn reference_name(raw: &str) -> Option<&str> {
    let name = raw.strip_prefix('$')?;
    if !name.is_empty()
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    {
        Some(name)
    } else {
        None
    }
}

pub(super) fn parse_composition(
    yaml: &str,
    vars: &VarTable,
) -> Result<(Vec<Entry>, Vec<CompositionWarning>), LoaderError> {
    let limits = limits_for(yaml);
    let lines = tokenize(yaml)?;
    let root = if lines.is_empty() {
        Node::Map(Vec::new())
    } else {
        let mut index = 0;
        let indent = lines[0].indent;
        parse_node(&lines, &mut index, indent, limits, 1)?
    };

    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    match root {
        // A bare top-level sequence is the patch form used by DSH's
        // `cordis.yml` snapshot fixtures.
        Node::Seq(items) => {
            let mut flat = Vec::new();
            for item in items {
                flatten_entry_nodes(item, &mut flat)?;
            }
            for (index, item) in flat.into_iter().enumerate() {
                entries.push(parse_entry(item, index, vars, limits, &mut warnings)?);
            }
        }
        Node::Map(pairs) => {
            for (key, node) in pairs {
                if key != "entries" {
                    continue;
                }
                let mut flat = Vec::new();
                for item in node.into_seq()? {
                    flatten_entry_nodes(item, &mut flat)?;
                }
                for (index, item) in flat.into_iter().enumerate() {
                    entries.push(parse_entry(item, index, vars, limits, &mut warnings)?);
                }
            }
        }
        other => {
            return Err(LoaderError::Structure(format!(
                "expected a mapping or sequence but got {}",
                other.kind()
            )));
        }
    }
    Ok((entries, warnings))
}
