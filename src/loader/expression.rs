//! `!!js` expression evaluation and `$name` value resolution.

use std::collections::BTreeMap;

use crate::config::Value;

use super::parser::{Limits, check_depth, reference_name};
use super::{LoaderError, VarTable};

/// Evaluate known DSH helper calls. Returns `Ok(None)` for other forms.
/// Numeric arithmetic helper used by `!!js`. Returns `None` for non-numeric
/// operands so a `+` in a string context can still fall through to a literal.
fn arithmetic(left: &Value, operator: &str, right: &Value) -> Option<Value> {
    let number = |value: &Value| -> Option<f64> {
        match value {
            Value::Integer(value) => Some(*value as f64),
            Value::Number(value) => Some(*value),
            _ => None,
        }
    };
    let a = number(left)?;
    let b = number(right)?;
    let result = match operator {
        "+" => a + b,
        "-" => a - b,
        "*" => a * b,
        "/" => {
            if b == 0.0 {
                return None;
            }
            a / b
        }
        _ => return None,
    };
    // Keep integer results as integers for stable comparisons.
    if result.fract() == 0.0 && result >= i64::MIN as f64 && result <= i64::MAX as f64 {
        Some(Value::Integer(result as i64))
    } else {
        Some(Value::Number(result))
    }
}

fn canonicalize_existing_ancestor(
    path: &std::path::Path,
) -> std::result::Result<std::path::PathBuf, String> {
    match std::fs::canonicalize(path) {
        Ok(resolved) => Ok(resolved),
        Err(_) => {
            let mut ancestor = path;
            let mut tail: Vec<std::ffi::OsString> = Vec::new();
            loop {
                if ancestor.exists() {
                    break;
                }
                let name = ancestor
                    .file_name()
                    .ok_or_else(|| "path has no resolvable existing ancestor".to_string())?;
                tail.push(name.to_os_string());
                ancestor = ancestor
                    .parent()
                    .ok_or_else(|| "path has no resolvable existing ancestor".to_string())?;
            }
            let mut resolved = std::fs::canonicalize(ancestor)
                .map_err(|error| format!("cannot resolve existing ancestor: {error}"))?;
            for component in tail.into_iter().rev() {
                resolved.push(component);
            }
            Ok(resolved)
        }
    }
}

fn evaluate_helper_call(
    expression: &str,
    vars: &VarTable,
    path: &str,
) -> Result<Option<Value>, LoaderError> {
    let Some(open) = expression.find('(') else {
        return Ok(None);
    };
    if !expression.ends_with(')') {
        return Ok(None);
    }
    let function = expression[..open].trim();
    let argument = expression[open + 1..expression.len() - 1].trim();
    let argument = argument
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .or_else(|| {
            argument
                .strip_prefix('\'')
                .and_then(|v| v.strip_suffix('\''))
        })
        .unwrap_or(argument);

    match function {
        "dshHomePath" => {
            let Some(home) = &vars.home_path else {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "dshHomePath requires VarTable::with_home_path".to_string(),
                });
            };
            let candidate = std::path::Path::new(argument);
            if candidate.as_os_str().is_empty()
                || candidate.is_absolute()
                || candidate.components().any(|component| {
                    matches!(
                        component,
                        std::path::Component::ParentDir
                            | std::path::Component::RootDir
                            | std::path::Component::Prefix(_)
                    )
                })
            {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "dshHomePath rejects empty, absolute, prefixed, or `..` paths"
                        .to_string(),
                });
            }
            let joined = home.join(candidate);
            let canonical_home = canonicalize_existing_ancestor(home).map_err(|reason| {
                LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("dshHomePath cannot resolve configured home: {reason}"),
                }
            })?;
            let canonical_joined = canonicalize_existing_ancestor(&joined).map_err(|reason| {
                LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("dshHomePath cannot resolve path: {reason}"),
                }
            })?;
            if !canonical_joined.starts_with(&canonical_home) {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "dshHomePath resolves outside the configured home".to_string(),
                });
            }
            Ok(Some(Value::String(
                canonical_joined.to_string_lossy().to_string(),
            )))
        }
        "process.cwd" => {
            let home = vars
                .home_path
                .as_ref()
                .ok_or_else(|| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "process.cwd requires VarTable::with_home_path".to_string(),
                })?;
            Ok(Some(Value::String(home.to_string_lossy().to_string())))
        }
        "process.execPath" => Ok(Some(Value::String("dsh".to_string()))),
        "String" => Ok(Some(Value::String(argument.to_string()))),
        "Number" => argument
            .parse::<i64>()
            .map(|value| Some(Value::Integer(value)))
            .map_err(|_| LoaderError::InvalidExpression {
                path: path.to_string(),
                expression: expression.to_string(),
                reason: format!("Number({argument:?}) is not an integer"),
            }),
        _ => Ok(None),
    }
}

/// Evaluate a `!!js` expression. Supported forms mirror the subset of
/// `cordis-plugin-include` that composition files use: a bare `$name`,
/// `${name}` interpolation inside a larger string, JSON-like literals
/// (`true` / `false` / `null` / numbers / quoted strings), and a flow array
/// of those. Anything else stays a literal string.
fn evaluate_expression(
    expression: &str,
    vars: &VarTable,
    path: &str,
    limits: Limits,
    depth: usize,
) -> Result<Value, LoaderError> {
    check_depth(limits, depth)?;
    let expression = expression.trim();

    // Nullish coalescing `??` has lower precedence than `||` but must be
    // consumed before the single-`?` ternary check below. Only null/undefined
    // (both represented by Value::Null here) take the right-hand side.
    if let Some((left, right)) = split_once_top_level(expression, "??") {
        let left_value = evaluate_expression(left.trim(), vars, path, limits, depth + 1)?;
        if left_value == Value::Null {
            return evaluate_expression(right.trim(), vars, path, limits, depth + 1);
        }
        return Ok(left_value);
    }

    // Ternary: `condition ? when_true : when_false`. The condition is
    // evaluated first, so references and comparisons work on both sides.
    if let Some((condition, rest)) = split_top_level_once(expression, '?') {
        // `?.` is optional member access, not a ternary: let it fall through
        // to evaluate_member_access.
        if rest.starts_with('.') {
            return evaluate_member_access(expression, vars, path)
                .map(|value| value.unwrap_or(Value::Null));
        }
        let (when_true, when_false) =
            split_top_level_once(rest, ':').ok_or_else(|| LoaderError::InvalidExpression {
                path: path.to_string(),
                expression: expression.to_string(),
                reason: "ternary needs `:`".to_string(),
            })?;
        let truthy = expression_truthy(&evaluate_expression(
            condition,
            vars,
            path,
            limits,
            depth + 1,
        )?);
        let selected = if truthy { when_true } else { when_false };
        return evaluate_expression(selected.trim(), vars, path, limits, depth + 1);
    }

    // Logical OR: lowest precedence among the logical operators.
    if let Some((left, right)) = split_once_top_level(expression, "||") {
        let left_truthy = expression_truthy(&evaluate_expression(
            left.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        let right_truthy = expression_truthy(&evaluate_expression(
            right.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        return Ok(Value::Bool(left_truthy || right_truthy));
    }

    // Logical AND.
    if let Some((left, right)) = split_once_top_level(expression, "&&") {
        let left_truthy = expression_truthy(&evaluate_expression(
            left.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        let right_truthy = expression_truthy(&evaluate_expression(
            right.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        return Ok(Value::Bool(left_truthy && right_truthy));
    }

    // Arithmetic on numeric operands. Require surrounding whitespace so
    // identifiers such as `working-directory` are never split on `-`.
    for operator in ["+", "-", "*", "/"] {
        if let Some((left, right)) = split_once_top_level(expression, operator) {
            let spaced =
                left.ends_with(char::is_whitespace) && right.starts_with(char::is_whitespace);
            if !spaced {
                continue;
            }
            let left_value = evaluate_expression(left.trim(), vars, path, limits, depth + 1)?;
            let right_value = evaluate_expression(right.trim(), vars, path, limits, depth + 1)?;
            if let Some(result) = arithmetic(&left_value, operator, &right_value) {
                return Ok(result);
            }
            // JS `+` concatenates when either side is a string.
            if operator == "+"
                && (matches!(left_value, Value::String(_))
                    || matches!(right_value, Value::String(_)))
            {
                return Ok(Value::String(format!(
                    "{}{}",
                    value_to_text(&left_value),
                    value_to_text(&right_value)
                )));
            }
        }
    }

    // Comparisons: `==`, `!=`, `>=`, `<=`, `>`, `<`. Operands are evaluated
    // as expressions and compared structurally; the result is a Bool.
    for operator in ["===", "!==", "==", "!=", ">=", "<=", ">", "<"] {
        if let Some((left, right)) = split_once_top_level(expression, operator) {
            let left_value = evaluate_expression(left.trim(), vars, path, limits, depth + 1)?;
            let right_value = evaluate_expression(right.trim(), vars, path, limits, depth + 1)?;
            return Ok(Value::Bool(compare_values(
                &left_value,
                operator,
                &right_value,
            )?));
        }
    }

    // Logical NOT (prefix). Placed after comparisons so `!=` is consumed first.
    if let Some(inner) = expression.strip_prefix('!') {
        let truthy = expression_truthy(&evaluate_expression(
            inner.trim(),
            vars,
            path,
            limits,
            depth + 1,
        )?);
        return Ok(Value::Bool(!truthy));
    }

    // DSH helper calls: `dshHomePath('sessions')` resolves against the
    // VarTable's configured home path. Other helpers are left as literals.
    if let Some(result) = evaluate_helper_call(expression, vars, path)? {
        return Ok(result);
    }

    // Member access: `$name[0]` (array index) or `$name.length` / `[0].length`.
    // Applied left-to-right so chains such as `$items[1].length` work.
    if let Some(result) = evaluate_member_access(expression, vars, path)? {
        return Ok(result);
    }

    // `undefined` is a JS literal, not a variable reference.
    if expression == "undefined" {
        return Ok(Value::Null);
    }

    // Bare reference: `$name` or a plain identifier inside `!!js`.
    let bare_name = reference_name(expression).or_else(|| {
        (!expression.is_empty()
            && expression
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
            && expression
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_alphabetic()))
        .then_some(expression)
    });
    if let Some(name) = bare_name {
        if let Some(value) = vars.get(name) {
            return Ok(value.clone());
        }
        // `$name` must resolve; a plain identifier that is not a variable is
        // kept as a literal string (e.g. `fast`).
        if name.starts_with('$') || name.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_') {
            return Err(LoaderError::UnresolvedReference {
                path: path.to_string(),
                name: name.to_string(),
            });
        }
    }

    // `${name}` interpolation: replace every occurrence with a textual form.
    // Backtick template literals: strip the ticks and interpolate ${name}.
    if expression.starts_with('`') && expression.ends_with('`') && expression.len() >= 2 {
        let inner = &expression[1..expression.len() - 1];
        return evaluate_expression(inner, vars, path, limits, depth + 1);
    }

    if expression.contains("${") {
        let mut rendered = String::new();
        let mut rest = expression;
        while let Some(start) = rest.find("${") {
            rendered.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let end = after
                .find('}')
                .ok_or_else(|| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "unterminated ${...}".to_string(),
                })?;
            let name = &after[..end];
            if name.contains("${") {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "nested interpolation is not supported".to_string(),
                });
            }
            let value = vars
                .get(name)
                .ok_or_else(|| LoaderError::UnresolvedReference {
                    path: path.to_string(),
                    name: name.to_string(),
                })?;
            rendered.push_str(&value_to_text(value));
            rest = &after[end + 1..];
        }
        rendered.push_str(rest);
        return Ok(Value::String(rendered));
    }

    // Literal forms.
    match expression {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        "null" | "" => return Ok(Value::Null),
        _ => {}
    }
    if let Ok(number) = expression.parse::<i64>() {
        return Ok(Value::Integer(number));
    }
    if let Ok(number) = expression.parse::<f64>() {
        return Ok(Value::Number(number));
    }
    // Upstream wraps JS expressions in quotes in YAML, e.g.
    // `!!js "process.env.FLAG !== '1'"`. When the quoted body contains a
    // recognizable operator or env reference, evaluate the inner expression.
    if expression.starts_with('"') && expression.ends_with('"') && expression.len() >= 2 {
        let inner = &expression[1..expression.len() - 1];
        let looks_like_expression = inner.contains("process.env")
            || inner.contains("$")
            || inner.contains("==")
            || inner.contains("!=")
            || inner.contains("&&")
            || inner.contains("||");
        if looks_like_expression {
            return evaluate_expression(inner, vars, path, limits, depth + 1);
        }
    }
    if expression.starts_with('"') && expression.ends_with('"') && expression.len() >= 2 {
        return Ok(Value::String(
            expression[1..expression.len() - 1].to_string(),
        ));
    }
    if expression.starts_with('\'') && expression.ends_with('\'') && expression.len() >= 2 {
        return Ok(Value::String(
            expression[1..expression.len() - 1].to_string(),
        ));
    }
    if expression.starts_with('[') && expression.ends_with(']') {
        let inner = &expression[1..expression.len() - 1];
        let mut items = Vec::new();
        for part in split_flow(inner) {
            items.push(evaluate_expression(
                part.trim(),
                vars,
                path,
                limits,
                depth + 1,
            )?);
        }
        return Ok(Value::Array(items));
    }
    if expression.starts_with('{') && expression.ends_with('}') {
        let inner = &expression[1..expression.len() - 1];
        let mut map = std::collections::BTreeMap::new();
        for part in split_flow(inner) {
            let (raw_key, raw_value) = split_top_level_once(part.trim(), ':').ok_or_else(|| {
                LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("invalid object entry {part:?}"),
                }
            })?;
            let key = raw_key
                .trim()
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .or_else(|| {
                    raw_key
                        .trim()
                        .strip_prefix('\'')
                        .and_then(|v| v.strip_suffix('\''))
                })
                .unwrap_or_else(|| raw_key.trim())
                .to_string();
            map.insert(
                key,
                evaluate_expression(raw_value.trim(), vars, path, limits, depth + 1)?,
            );
        }
        return Ok(Value::Object(map));
    }
    Ok(Value::String(expression.to_string()))
}

/// Split at the first top-level occurrence of `separator`, ignoring quoted
/// strings and nested brackets. Used for ternaries and comparisons.
pub(super) fn split_once_top_level<'a>(
    input: &'a str,
    separator: &str,
) -> Option<(&'a str, &'a str)> {
    if separator.is_empty() {
        return None;
    }
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '[' | '{' | '(' if quote.is_none() => depth += 1,
            ']' | '}' | ')' if quote.is_none() => depth = depth.saturating_sub(1),
            _ => {}
        }
        if quote.is_none() && depth == 0 && input[index..].starts_with(separator) {
            return Some((&input[..index], &input[index + separator.len()..]));
        }
    }
    None
}

fn split_top_level_once(input: &str, separator: char) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '[' | '{' | '(' if quote.is_none() => depth += 1,
            ']' | '}' | ')' if quote.is_none() => depth = depth.saturating_sub(1),
            c if c == separator && quote.is_none() && depth == 0 => {
                return Some((&input[..index], &input[index + c.len_utf8()..]));
            }
            _ => {}
        }
    }
    None
}

fn expression_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Integer(value) => *value != 0,
        Value::Number(value) => *value != 0.0,
        Value::String(value) => !value.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Reference(name) => !name.is_empty(),
    }
}

fn compare_values(left: &Value, operator: &str, right: &Value) -> Result<bool, LoaderError> {
    let equal = left == right;
    match operator {
        "===" | "==" => Ok(equal),
        "!==" | "!=" => Ok(!equal),
        ">" | "<" | ">=" | "<=" => {
            let ordering = match (left, right) {
                (Value::Integer(a), Value::Integer(b)) => a.cmp(b),
                (Value::Number(a), Value::Number(b)) => a
                    .partial_cmp(b)
                    .ok_or_else(|| LoaderError::Structure("non-comparable numbers".to_string()))?,
                (Value::String(a), Value::String(b)) => a.cmp(b),
                _ => {
                    return Err(LoaderError::Structure(format!(
                        "cannot compare {left:?} and {right:?}"
                    )));
                }
            };
            Ok(match operator {
                ">" => ordering.is_gt(),
                "<" => ordering.is_lt(),
                ">=" => ordering.is_ge(),
                _ => ordering.is_le(),
            })
        }
        _ => Err(LoaderError::Structure(format!(
            "unknown operator {operator}"
        ))),
    }
}

/// Evaluate `$name[0]`, `$name.length`, `$name.0` and chains thereof.
/// Returns `Ok(None)` when the expression has no member access at all.
fn evaluate_member_access(
    expression: &str,
    vars: &VarTable,
    path: &str,
) -> Result<Option<Value>, LoaderError> {
    // Split the leading identifier from the rest of the chain.
    let bytes = expression.as_bytes();
    let mut end = 0usize;
    while end < bytes.len() {
        let ch = bytes[end] as char;
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || (ch == '$' && end == 0) {
            end += 1;
        } else {
            break;
        }
    }
    if end == 0 || end == expression.len() {
        return Ok(None);
    }
    let head = &expression[..end];
    let tail = &expression[end..];
    if !tail.starts_with('[') && !tail.starts_with('.') {
        return Ok(None);
    }

    let name = head.strip_prefix('$').unwrap_or(head);
    let mut value = vars
        .get(name)
        .cloned()
        .unwrap_or(Value::String(head.to_string()));

    // DSH-style `process.env.FOO` / `env.FOO` lookups resolve against the
    // VarTable's `env.FOO` entries (populated by `VarTable::from_env`).
    if (head == "process" && (tail.starts_with(".env.") || tail.starts_with("?.env.")))
        || head == "env"
    {
        let env_name = if head == "process" {
            let marker = if tail.starts_with("?.") {
                "?.env."
            } else {
                ".env."
            };
            let rest = &tail[marker.len()..];
            // Strip a trailing `?.trim()` etc. — only the env name is needed.
            rest.split("?.").next().unwrap_or(rest)
        } else {
            &tail[1..]
        };
        let key = format!("env.{env_name}");
        let value = vars.get(&key).cloned().unwrap_or(Value::Null);
        // `process.env.X?.trim()` – apply optional trim after the env lookup.
        if value != Value::Null
            && tail.contains("?.trim()")
            && let Value::String(text) = value
        {
            return Ok(Some(Value::String(text.trim().to_string())));
        }
        return Ok(Some(value));
    }

    // Allowlisted process properties without a call (e.g. `process.execPath`).
    // Return a stable alias, not the host executable path.
    if head == "process" && tail.starts_with('.') {
        let property = &tail[1..];
        if property == "execPath" {
            return Ok(Some(Value::String("dsh".to_string())));
        }
    }

    let mut rest = tail;
    while !rest.is_empty() {
        if let Some(after_open) = rest.strip_prefix('[') {
            let close = after_open
                .find(']')
                .ok_or_else(|| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "unterminated [".to_string(),
                })?;
            let index_text = after_open[..close].trim();
            let index: usize = index_text
                .parse()
                .map_err(|_| LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: format!("invalid array index {index_text:?}"),
                })?;
            value = match value {
                Value::Array(items) => items.get(index).cloned().unwrap_or(Value::Null),
                Value::Object(map) => map.get(index_text).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            rest = &after_open[close + 1..];
        } else if let Some(after_dot) = rest.strip_prefix("?.") {
            // Optional member access: short-circuit the whole chain on null.
            if value == Value::Null {
                return Ok(Some(Value::Null));
            }
            let mut prop_end = 0usize;
            for ch in after_dot.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    prop_end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if prop_end == 0 {
                return Ok(Some(Value::Null));
            }
            let property = &after_dot[..prop_end];
            let after_prop = &after_dot[prop_end..];
            if after_prop.starts_with('(') {
                // Optional method call, e.g. `process.env.X?.trim()`.
                let close = after_prop
                    .find(')')
                    .ok_or_else(|| LoaderError::InvalidExpression {
                        path: path.to_string(),
                        expression: expression.to_string(),
                        reason: format!("unterminated {property}("),
                    })?;
                value = match (&value, property) {
                    (Value::String(text), "trim") => Value::String(text.trim().to_string()),
                    _ => Value::Null,
                };
                rest = &after_prop[close + 1..];
            } else {
                value = match (&value, property) {
                    (Value::String(text), "length") => Value::Integer(text.chars().count() as i64),
                    (Value::Array(items), "length") => Value::Integer(items.len() as i64),
                    (Value::Object(map), _) => map.get(property).cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                rest = after_prop;
            }
        } else if let Some(after_dot) = rest.strip_prefix('.') {
            let mut prop_end = 0usize;
            for ch in after_dot.chars() {
                if ch.is_ascii_alphanumeric() || ch == '_' {
                    prop_end += ch.len_utf8();
                } else {
                    break;
                }
            }
            if prop_end == 0 {
                return Err(LoaderError::InvalidExpression {
                    path: path.to_string(),
                    expression: expression.to_string(),
                    reason: "expected property after '.'".to_string(),
                });
            }
            let property = &after_dot[..prop_end];
            let after_prop = &after_dot[prop_end..];
            if after_prop.starts_with('(') {
                // A method call on the current value: .includes(x) / .startsWith(x)
                let close = after_prop
                    .find(')')
                    .ok_or_else(|| LoaderError::InvalidExpression {
                        path: path.to_string(),
                        expression: expression.to_string(),
                        reason: format!("unterminated {property}("),
                    })?;
                let arg_text = after_prop[1..close].trim();
                let arg = arg_text
                    .strip_prefix('"')
                    .and_then(|value| value.strip_suffix('"'))
                    .or_else(|| {
                        arg_text
                            .strip_prefix('\'')
                            .and_then(|v| v.strip_suffix('\''))
                    })
                    .unwrap_or(arg_text);
                value = match (&value, property) {
                    (Value::String(text), "trim") => Value::String(text.trim().to_string()),
                    (Value::String(text), "includes") => Value::Bool(text.contains(arg)),
                    (Value::String(text), "startsWith") => Value::Bool(text.starts_with(arg)),
                    (Value::String(text), "endsWith") => Value::Bool(text.ends_with(arg)),
                    (Value::Array(items), "includes") => {
                        Value::Bool(items.iter().any(|item| match item {
                            Value::String(text) => text == arg,
                            _ => false,
                        }))
                    }
                    _ => Value::Null,
                };
                rest = &after_prop[close + 1..];
            } else {
                value = match (&value, property) {
                    (Value::String(text), "length") => Value::Integer(text.chars().count() as i64),
                    (Value::Array(items), "length") => Value::Integer(items.len() as i64),
                    (Value::Object(map), _) => map.get(property).cloned().unwrap_or(Value::Null),
                    _ => Value::Null,
                };
                rest = after_prop;
            }
        } else {
            break;
        }
    }
    Ok(Some(value))
}

fn split_flow(input: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut quote: Option<char> = None;
    for (index, ch) in input.char_indices() {
        match ch {
            '"' | '\'' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '[' | '{' if quote.is_none() => depth += 1,
            ']' | '}' if quote.is_none() => depth = depth.saturating_sub(1),
            ',' if quote.is_none() && depth == 0 => {
                parts.push(&input[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    if !input[start..].trim().is_empty() {
        parts.push(&input[start..]);
    }
    parts
}

fn value_to_text(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Integer(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        Value::Reference(name) => format!("${name}"),
        Value::Array(_) | Value::Object(_) => "".to_string(),
    }
}

pub(super) fn resolve_value(
    value: Value,
    vars: &VarTable,
    path: &str,
    limits: Limits,
    depth: usize,
) -> Result<Value, LoaderError> {
    check_depth(limits, depth)?;
    match value {
        Value::Reference(name) => {
            if let Some(expression) = name.strip_prefix("expr:") {
                return evaluate_expression(expression, vars, path, limits, depth);
            }
            vars.get(&name)
                .cloned()
                .ok_or_else(|| LoaderError::UnresolvedReference {
                    path: path.to_string(),
                    name,
                })
        }
        Value::Array(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for (index, item) in items.into_iter().enumerate() {
                resolved.push(resolve_value(
                    item,
                    vars,
                    &format!("{path}[{index}]"),
                    limits,
                    depth + 1,
                )?);
            }
            Ok(Value::Array(resolved))
        }
        Value::Object(map) => {
            let mut resolved = BTreeMap::new();
            for (key, item) in map {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                resolved.insert(
                    key,
                    resolve_value(item, vars, &child_path, limits, depth + 1)?,
                );
            }
            Ok(Value::Object(resolved))
        }
        other => Ok(other),
    }
}
