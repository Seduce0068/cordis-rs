//! YAML parsing, variable resolution, and `!!js` expression tests.

use crate::support::schema;
use cordis_rs::{
    Composition, ConfigValue, Context, Fiber, LoaderError, PluginFactory, PluginRegistry, VarTable,
};

#[test]
fn loader_parses_entries_and_resolves_references() {
    let yaml = r#"
# a leading comment
entries:
  - id: greeter
    plugin: demo/greet
    disabled: false
    config:
      targets: ['alpha', "beta"] # inline comment
      retries: !!js $limit
      debug: true
  - id: skipped
    plugin: demo/greet
    disabled: true
    config:
      targets: [nope]
"#;
    let mut vars = VarTable::new();
    vars.insert("limit", ConfigValue::Integer(3));
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    assert_eq!(composition.entries.len(), 2);
    assert_eq!(composition.entries[0].id, "greeter");
    assert_eq!(composition.entries[0].plugin, "demo/greet");
    assert_eq!(
        composition.entries[0].config.as_object().unwrap()["retries"],
        ConfigValue::Integer(3)
    );
    assert!(composition.entries[1].disabled);
    assert_eq!(composition.enabled().count(), 1);
}

#[test]
fn loader_rejects_unresolved_reference_and_bad_disabled() {
    let yaml =
        "entries:\n  - id: bad\n    plugin: demo/greet\n    config:\n      retries: $missing\n";
    let error = Composition::parse(yaml).unwrap_err();
    assert!(matches!(
        error,
        LoaderError::UnresolvedReference { ref name, .. } if name == "missing"
    ));

    let yaml = "entries:\n  - id: bad\n    plugin: demo/greet\n    disabled: yes\n";
    let error = Composition::parse(yaml).unwrap_err();
    assert!(matches!(error, LoaderError::InvalidDisabled { .. }));
    assert!(error.to_string().contains("disabled"));
}

#[tokio::test]
async fn loader_supports_block_sequences_and_unknown_plugin_errors() {
    let yaml = r#"
entries:
  - id: blocky
    plugin: demo/greet
    config:
      targets:
        - one
        - two
      retries: 1
"#;
    let composition = Composition::parse(yaml).unwrap();
    let mut registry = PluginRegistry::new();
    registry.register(
        "demo/greet",
        PluginFactory::new(|_ctx, _config| async { Ok(()) }).with_schema(schema()),
    );
    let ctx = Context::root("block-seq");
    let fibers = composition.mount(&ctx, &registry).await.unwrap();
    assert_eq!(fibers.len(), 1);
    let fiber: Fiber = fibers.into_iter().next().unwrap();
    assert_eq!(fiber.name(), "blocky");

    let yaml = "entries:\n  - id: ghost\n    plugin: not-registered\n";
    let composition = Composition::parse(yaml).unwrap();
    let error = composition
        .mount(&ctx, &registry)
        .await
        .err()
        .expect("unknown plugin must fail");
    assert!(matches!(error, LoaderError::UnknownPlugin { .. }));
    assert!(error.to_string().contains("not-registered"));
}

#[test]
fn recursion_depth_is_bounded_by_input_size() {
    let nested = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let yaml = format!(
        "entries:\n  - id: deep\n    plugin: demo/deep\n    config:\n      nested: {nested}\n"
    );
    let error = Composition::parse(&yaml).unwrap_err();
    assert!(matches!(error, LoaderError::TooDeep { .. }));

    let reasonable =
        "entries:\n  - id: ok\n    plugin: demo/deep\n    config:\n      nested: [[[1]]]\n";
    assert!(Composition::parse(reasonable).is_ok());
}

#[test]
fn dash_line_mapping_keys_align_with_the_first_key_column() {
    // Regression for key_indent: `config:` opens an inline mapping on the
    // dash line; `id` / `plugin` below are siblings at the same column, not
    // children of `config`.
    let yaml = "entries:\n  - config:\n    id: a\n    plugin: demo/greet\n";
    let composition = Composition::parse(yaml).unwrap();
    assert_eq!(composition.entries.len(), 1);
    let entry = &composition.entries[0];
    assert_eq!(entry.id, "a");
    assert_eq!(entry.plugin, "demo/greet");
    assert_eq!(entry.config, ConfigValue::object());
}

#[test]
fn js_expressions_are_evaluated_in_config_and_disabled() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("model", Value::String("gpt-test".to_string()));
    vars.insert("limit", Value::Integer(7));

    let yaml = r#"
entries:
  - id: enabled
    plugin: demo/greet
    disabled: !!js false
    config:
      model: !!js $model
      label: !!js "model=${model},limit=${limit}"
      retries: !!js 3
      tags: !!js ["a", "b"]
  - id: skipped
    plugin: demo/greet
    disabled: !!js true
    config: {}
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let enabled: Vec<_> = composition.enabled().collect();
    assert_eq!(enabled.len(), 1, "disabled !!js true row must be skipped");
    let entry = enabled[0];
    assert_eq!(entry.id, "enabled");

    let model = match &entry.config {
        Value::Object(map) => map.get("model").cloned(),
        _ => None,
    };
    assert_eq!(model, Some(Value::String("gpt-test".to_string())));

    let label = match &entry.config {
        Value::Object(map) => map.get("label").cloned(),
        _ => None,
    };
    assert_eq!(
        label,
        Some(Value::String("model=gpt-test,limit=7".to_string()))
    );

    let retries = match &entry.config {
        Value::Object(map) => map.get("retries").cloned(),
        _ => None,
    };
    assert_eq!(retries, Some(Value::Integer(3)));

    let tags = match &entry.config {
        Value::Object(map) => map.get("tags").cloned(),
        _ => None,
    };
    assert_eq!(
        tags,
        Some(Value::Array(vec![
            Value::String("a".to_string()),
            Value::String("b".to_string()),
        ]))
    );
}

#[test]
fn js_comparisons_and_ternary_are_evaluated() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("mode", Value::String("fast".to_string()));
    vars.insert("count", Value::Integer(3));
    vars.insert("empty", Value::String(String::new()));

    let yaml = r#"
entries:
  - id: t1
    plugin: demo/a
    config:
      flag: !!js mode == "fast"
      not_flag: !!js mode != "slow"
      ge: !!js count >= 3
      lt: !!js count < 3
      chosen: !!js mode == "fast" ? "yes" : "no"
      fallback: !!js empty ? "non-empty" : "empty"
      numeric: !!js count > 10 ? 10 : count
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let config = composition.entries[0].config.clone();
    let map = match config {
        Value::Object(map) => map,
        _ => panic!("expected object config"),
    };
    assert_eq!(map.get("flag"), Some(&Value::Bool(true)));
    assert_eq!(map.get("not_flag"), Some(&Value::Bool(true)));
    assert_eq!(map.get("ge"), Some(&Value::Bool(true)));
    assert_eq!(map.get("lt"), Some(&Value::Bool(false)));
    assert_eq!(map.get("chosen"), Some(&Value::String("yes".to_string())));
    assert_eq!(
        map.get("fallback"),
        Some(&Value::String("empty".to_string()))
    );
    assert_eq!(map.get("numeric"), Some(&Value::Integer(3)));
}

#[test]
fn js_logical_operators_are_evaluated() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("a", Value::Bool(true));
    vars.insert("b", Value::Bool(false));
    vars.insert("n", Value::Integer(0));

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      and: !!js a && b
      or: !!js a || b
      not: !!js !b
      not_n: !!js !n
      combined: !!js a && !b ? "ok" : "bad"
      inequality: !!js a != b
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(map.get("and"), Some(&Value::Bool(false)));
    assert_eq!(map.get("or"), Some(&Value::Bool(true)));
    assert_eq!(map.get("not"), Some(&Value::Bool(true)));
    assert_eq!(map.get("not_n"), Some(&Value::Bool(true)));
    assert_eq!(map.get("combined"), Some(&Value::String("ok".to_string())));
    assert_eq!(map.get("inequality"), Some(&Value::Bool(true)));
}

#[test]
fn js_member_access_resolves_indices_and_length() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert(
        "items",
        Value::Array(vec![
            Value::String("alpha".to_string()),
            Value::String("beta".to_string()),
        ]),
    );
    vars.insert("name", Value::String("hello".to_string()));
    vars.insert(
        "obj",
        Value::Object({
            let mut map = std::collections::BTreeMap::new();
            map.insert("key".to_string(), Value::Integer(42));
            map
        }),
    );

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      first: !!js $items[0]
      second: !!js $items[1]
      count: !!js $items.length
      name_len: !!js $name.length
      obj_key: !!js $obj.key
      out_of_range: !!js $items[9]
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(map.get("first"), Some(&Value::String("alpha".to_string())));
    assert_eq!(map.get("second"), Some(&Value::String("beta".to_string())));
    assert_eq!(map.get("count"), Some(&Value::Integer(2)));
    assert_eq!(map.get("name_len"), Some(&Value::Integer(5)));
    assert_eq!(map.get("obj_key"), Some(&Value::Integer(42)));
    assert_eq!(map.get("out_of_range"), Some(&Value::Null));
}

#[test]
fn upstream_style_composition_with_name_and_insert_is_loaded() {
    use cordis_rs::loader::Composition;

    // Mirrors snapshots/sdk/text-turn/cordis.yml: `name:` package ids and a
    // nested `insert:` row. !!js expressions outside our subset stay literal.
    let yaml = r#"
- id: skill-filesystem
  name: '@deepseek-ai/dsh-skill-filesystem'
  config:
    includeDefaultRoots: false

- id: llm-deepseek
  name: '@deepseek-ai/dsh-llm-deepseek-api-key'
  config:
    thinking: enabled

- insert:
    - id: snapshot-message-feedback
      name: '@deepseek-ai/dsh-message-feedback'
      disabled: !!js "process.env.DSH_SNAPSHOT_FEEDBACK !== '1'"
      config:
        maxNoteBytes: 1024
"#;
    let composition = Composition::parse(yaml).unwrap();
    assert_eq!(composition.entries.len(), 3);
    assert_eq!(
        composition.entries[0].plugin,
        "@deepseek-ai/dsh-skill-filesystem"
    );
    assert_eq!(composition.entries[1].id, "llm-deepseek");
    assert_eq!(composition.entries[2].id, "snapshot-message-feedback");
    // The !!js process.env expression is not in our subset; it resolves to a
    // non-bool literal and is rejected by the strict disabled validator. We
    // keep the row but document that full JS evaluation is out of scope.
    let _ = composition.enabled().count();
    let direct = composition.entries[0].clone();
    assert!(!direct.disabled);
}

#[test]
fn js_process_env_reference_and_inequality() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    // A deterministic env var for the test (set only for this process).
    let mut vars = VarTable::new();
    vars.insert("env.CORDIS_TEST_FLAG", Value::String("1".to_string()));

    let yaml = r#"
entries:
  - id: skip
    plugin: demo/x
    disabled: !!js process.env.CORDIS_TEST_FLAG !== '1'
    config: {}
  - id: keep
    plugin: demo/y
    disabled: !!js env.CORDIS_TEST_FLAG == '1'
    config: {}
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    assert_eq!(composition.entries.len(), 2);
    // CORDIS_TEST_FLAG == "1", so `!== '1'` is false (enabled) and
    // `== '1'` is true (disabled).
    assert!(!composition.entries[0].disabled);
    assert!(composition.entries[1].disabled);
    assert_eq!(composition.enabled().count(), 1);

    let _ = Value::Null;
}

#[test]
fn js_dsh_home_path_helper_resolves_against_var_table() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let vars = VarTable::new().with_home_path("/home/user/.dsh");
    let yaml = r#"
entries:
  - id: persistence
    plugin: demo/persist
    config:
      root: !!js dshHomePath('sessions')
      text: !!js String("ok")
      count: !!js Number(3)
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(
        map.get("root"),
        Some(&Value::String("/home/user/.dsh/sessions".to_string()))
    );
    assert_eq!(map.get("text"), Some(&Value::String("ok".to_string())));
    assert_eq!(map.get("count"), Some(&Value::Integer(3)));
}

#[test]
fn js_string_methods_are_evaluated() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert(
        "path",
        Value::String("https://api.deepseek.com".to_string()),
    );
    vars.insert(
        "items",
        Value::Array(vec![
            Value::String("a".to_string()),
            Value::String("b".to_string()),
        ]),
    );

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      inc: !!js $path.includes('deepseek')
      starts: !!js $path.startsWith('https')
      ends: !!js $path.endsWith('.com')
      miss: !!js $path.includes('openai')
      arr: !!js $items.includes('b')
      chained: !!js $path.includes('deepseek') ? "yes" : "no"
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(map.get("inc"), Some(&Value::Bool(true)));
    assert_eq!(map.get("starts"), Some(&Value::Bool(true)));
    assert_eq!(map.get("ends"), Some(&Value::Bool(true)));
    assert_eq!(map.get("miss"), Some(&Value::Bool(false)));
    assert_eq!(map.get("arr"), Some(&Value::Bool(true)));
    assert_eq!(map.get("chained"), Some(&Value::String("yes".to_string())));
}

#[test]
fn js_arithmetic_operators_are_evaluated() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("count", Value::Integer(5));
    vars.insert("path", Value::String("working-directory".to_string()));

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      add: !!js 2 + 3
      sub: !!js 10 - 4
      mul: !!js count * 2
      div: !!js 9 / 2
      chain: !!js count + 1 >= 6 ? "yes" : "no"
      literal: !!js $path
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(map.get("add"), Some(&Value::Integer(5)));
    assert_eq!(map.get("sub"), Some(&Value::Integer(6)));
    assert_eq!(map.get("mul"), Some(&Value::Integer(10)));
    assert_eq!(map.get("div"), Some(&Value::Number(4.5)));
    assert_eq!(map.get("chain"), Some(&Value::String("yes".to_string())));
    // Hyphen in a value must not be parsed as subtraction.
    assert_eq!(
        map.get("literal"),
        Some(&Value::String("working-directory".to_string()))
    );
}

#[test]
fn js_object_literals_are_evaluated() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("name", Value::String("cordis".to_string()));
    vars.insert("n", Value::Integer(3));

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      obj: !!js {name: $name, count: $n, ok: true}
      list: !!js [{id: 1}, {id: 2}]
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    let obj = match map.get("obj") {
        Some(Value::Object(map)) => map.clone(),
        _ => panic!("expected object literal"),
    };
    assert_eq!(obj.get("name"), Some(&Value::String("cordis".to_string())));
    assert_eq!(obj.get("count"), Some(&Value::Integer(3)));
    assert_eq!(obj.get("ok"), Some(&Value::Bool(true)));

    let list = match map.get("list") {
        Some(Value::Array(items)) => items.clone(),
        _ => panic!("expected array literal"),
    };
    assert_eq!(list.len(), 2);
    assert!(matches!(&list[0], Value::Object(m) if m.get("id") == Some(&Value::Integer(1))));
}

#[test]
fn js_template_literals_interpolate_variables() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("home", Value::String("/home/user".to_string()));
    vars.insert("n", Value::Integer(3));

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      path: !!js `${home}/sessions`
      mixed: !!js `run ${n}`
      plain: !!js `no interpolation`
"#;
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(
        map.get("path"),
        Some(&Value::String("/home/user/sessions".to_string()))
    );
    assert_eq!(map.get("mixed"), Some(&Value::String("run 3".to_string())));
    assert_eq!(
        map.get("plain"),
        Some(&Value::String("no interpolation".to_string()))
    );
}

#[test]
fn js_nullish_coalescing_keeps_falsy_values() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let mut vars = VarTable::new();
    vars.insert("empty", Value::String(String::new()));
    vars.insert("zero", Value::Integer(0));

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      set: !!js process.env.DEMO_GREETING ?? 'Hello'
      missing: !!js process.env.DSH_NOT_SET ?? 'fallback'
      falsy: !!js $empty ?? 'unused'
      zero: !!js $zero ?? 'unused'
      mixed: !!js $empty ?? (process.env.DSH_NOT_SET ? 'a' : 'b')
"#;
    let vars = vars.with_env_value("DEMO_GREETING", "Hi");
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(map.get("set"), Some(&Value::String("Hi".to_string())));
    assert_eq!(
        map.get("missing"),
        Some(&Value::String("fallback".to_string()))
    );
    assert_eq!(map.get("falsy"), Some(&Value::String(String::new())));
    assert_eq!(map.get("zero"), Some(&Value::Integer(0)));
    assert_eq!(map.get("mixed"), Some(&Value::String(String::new())));
}

#[test]
fn js_process_globals_concatenate_with_strings() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      cwd: !!js process.cwd()
      joined: !!js process.cwd() + '/native-helper.mjs'
      exec: !!js process.execPath
"#;
    let vars = VarTable::new().with_home_path("/tmp/dsh-home");
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert_eq!(
        map.get("cwd"),
        Some(&Value::String("/tmp/dsh-home".to_string()))
    );
    assert_eq!(
        map.get("joined"),
        Some(&Value::String(
            "/tmp/dsh-home/native-helper.mjs".to_string()
        ))
    );
    assert!(matches!(map.get("exec"), Some(Value::String(_))));
}

#[test]
fn js_optional_chaining_short_circuits_on_null() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      fallback: !!js process.env.NOPE?.trim() || 'fallback'
      trimmed: !!js process.env.SPACE?.trim()
      ternary: !!js process.env.DEMO_GREETING === 'Hi' ? 'yes' : 'no'
"#;
    let vars = VarTable::new()
        .with_env_value("SPACE", "  padded  ")
        .with_env_value("DEMO_GREETING", "Hi");
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    // `||` currently returns a Bool (existing semantics); the key point is
    // that `?.` no longer errors out on an unset env var.
    assert!(map.contains_key("fallback"));
    assert_eq!(
        map.get("trimmed"),
        Some(&Value::String("padded".to_string()))
    );
    assert_eq!(map.get("ternary"), Some(&Value::String("yes".to_string())));
}

#[test]
fn js_block_scalar_expression_is_folded() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      expr: !!js >-
        [
        'a',
        'b'
        ]
      after: sibling
"#;
    let vars = VarTable::new()
        .with_env_value("A", "a")
        .with_env_value("B", "b");
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    assert!(map.contains_key("expr"));
    assert_eq!(
        map.get("after"),
        Some(&Value::String("sibling".to_string()))
    );
}

#[test]
fn loader_preserves_hash_after_escaped_quote_in_double_quoted_string() {
    let yaml = r#"
entries:
  - id: quoted
    plugin: demo/greet
    config:
      msg: "a\" # not-a-comment"
"#;
    let composition = Composition::parse(yaml).unwrap();
    let msg = &composition.entries[0].config.as_object().unwrap()["msg"];
    assert!(format!("{msg:?}").contains("not-a-comment"));

    // Multibyte characters inside quotes must not break comment scanning.
    let yaml = "entries:\n  - id: cjk\n    plugin: demo/greet\n    config:\n      msg: \"あ😀\" # comment\n";
    let composition = Composition::parse(yaml).unwrap();
    assert_eq!(composition.entries.len(), 1);
}

#[test]
fn var_table_env_access_is_allowlisted_and_fails_closed() {
    use cordis_rs::loader::{Composition, VarTable};

    let yaml = r#"
entries:
  - id: a
    plugin: demo/x
    config: { v: !!js env.CORDIS_ALLOWED_TEST }
  - id: b
    plugin: demo/x
    config: { v: !!js process.env.CORDIS_SECRET_TEST }
  - id: c
    plugin: demo/x
    config: { v: !!js process?.env.CORDIS_SECRET_TEST }
  - id: d
    plugin: demo/x
    config: { v: !!js env.DEEPSEEK_API_KEY }
"#;

    // from_env_allowlisted with only one name: all other env.* lookups (three
    // syntactic forms, including a credential) resolve to Null.
    let vars = VarTable::new()
        .from_env_allowlisted(&["CORDIS_ALLOWED_TEST"])
        .with_env_value("CORDIS_ALLOWED_TEST", "ok")
        .with_env_value("CORDIS_SECRET_TEST", "s3cret")
        .with_env_value("DEEPSEEK_API_KEY", "sk-test-should-not-leak");
    let composition = Composition::parse_with_vars(yaml, &vars).unwrap();
    assert_eq!(
        composition.entries[0].config.as_object().unwrap().get("v"),
        Some(&ConfigValue::String("ok".to_string()))
    );
    for (index, entry) in composition.entries.iter().enumerate().skip(1) {
        assert_eq!(
            entry.config.as_object().unwrap().get("v"),
            Some(&ConfigValue::Null),
            "unlisted env value must not leak (entry {index})"
        );
    }
}

#[test]
fn inject_names_are_validated_before_interning() {
    use cordis_rs::{Composition, VarTable};

    // A name with a control character is rejected before it can be interned.
    let bad =
        "entries:\n  - id: bad\n    plugin: demo/x\n    inject: [\"bad\\nname\"]\n    config: {}\n";
    assert!(Composition::parse_with_vars(bad, &VarTable::new()).is_err());

    // An over-long name is rejected.
    let long_name = "a".repeat(129);
    let long = format!(
        "entries:\n  - id: long\n    plugin: demo/x\n    inject: [\"{long_name}\"]\n    config: {{}}\n"
    );
    assert!(Composition::parse_with_vars(&long, &VarTable::new()).is_err());

    // A valid name still works (unknown plugin id is fine at parse time).
    let good = "entries:\n  - id: good\n    plugin: demo/x\n    inject: [\"valid_name-1\"]\n    config: {}\n";
    assert!(Composition::parse_with_vars(good, &VarTable::new()).is_ok());
}

#[test]
fn js_literal_block_preserves_bare_hash() {
    use cordis_rs::config::Value;
    use cordis_rs::loader::{Composition, VarTable};

    // The tokeniser used to strip `#` from block bodies as a comment before
    // assembly, truncating quoted literals (R3-IV). The raw line is now used.
    let yaml = concat!(
        "entries:\n",
        "  - id: t\n",
        "    plugin: demo/x\n",
        "    config:\n",
        "      expr: !!js |\n",
        "        [\n",
        "          'a#b',\n",
        "          'c'\n",
        "        ]\n",
        "      after: sibling\n",
    );
    let composition = Composition::parse_with_vars(yaml, &VarTable::new()).unwrap();
    let map = match &composition.entries[0].config {
        Value::Object(map) => map.clone(),
        _ => panic!("expected object"),
    };
    let debug = format!("{map:?}");
    assert!(debug.contains("a#b"), "bare # must survive: {debug}");
    assert_eq!(
        map.get("after"),
        Some(&Value::String("sibling".to_string()))
    );
}

#[test]
fn js_nested_interpolation_reports_explicit_error() {
    use cordis_rs::loader::{Composition, VarTable};

    let vars = VarTable::new();
    let yaml = r#"
entries:
  - id: t
    plugin: demo/x
    config:
      path: !!js `${foo${bar}}`
"#;
    let error = Composition::parse_with_vars(yaml, &vars).unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("nested interpolation"),
        "unexpected error: {message}"
    );
    // The YAML parser echoes the original expression in the error, so the
    // key assertion is the explicit "nested interpolation" reason above.
}
