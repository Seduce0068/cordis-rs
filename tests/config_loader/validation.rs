//! Validation, schema, and config warning tests.

use crate::support::{raw_object, schema};
use cordis_rs::{ConfigValue, FieldType, ValidationErrors, ValidationReason};

#[test]
fn validator_detects_missing_and_type_mismatch_with_field_names() {
    let raw = raw_object(vec![(
        "targets",
        ConfigValue::String("not-an-array".into()),
    )]);
    let errors = cordis_rs::validate_config(&schema(), &raw).unwrap_err();
    let paths: Vec<_> = errors.iter().map(|error| error.path.as_str()).collect();
    assert!(paths.contains(&"targets"));
    assert!(errors.iter().any(|error| {
        matches!(
            error.reason,
            ValidationReason::TypeMismatch {
                expected: FieldType::Array,
                ..
            }
        )
    }));
    assert!(errors.iter().all(|error| !error.path.is_empty()));
}

#[test]
fn validator_detects_range_and_element_type_errors() {
    let raw = raw_object(vec![
        (
            "targets",
            ConfigValue::Array(vec![
                ConfigValue::String("ok".into()),
                ConfigValue::Integer(7),
            ]),
        ),
        ("retries", ConfigValue::Integer(9)),
    ]);
    let errors = cordis_rs::validate_config(&schema(), &raw).unwrap_err();
    assert!(errors.iter().any(|error| error.path == "targets[1]"));
    assert!(errors.iter().any(|error| error.path == "retries"));
    assert!(
        errors
            .iter()
            .any(|error| matches!(error.reason, ValidationReason::OutOfRange { .. }))
    );
    assert!(ValidationErrors(errors).to_string().contains("retries"));
}

#[test]
fn validator_applies_defaults_and_keeps_valid_values() {
    let raw = raw_object(vec![(
        "targets",
        ConfigValue::Array(vec![ConfigValue::String("alpha".into())]),
    )]);
    let validated = cordis_rs::validate_config(&schema(), &raw).unwrap();
    let map = validated.as_object().unwrap();
    assert_eq!(map["greeting"], ConfigValue::String("Hello".into()));
    assert_eq!(map["targets"], raw.as_object().unwrap()["targets"]);
    assert!(!map.contains_key("retries"));
}

#[test]
fn integer_range_validation_uses_exact_i64_comparison() {
    use cordis_rs::{ConfigValue, FieldSpec, FieldType, ValidationReason, validate_config};
    use std::collections::BTreeMap;

    fn run(spec: FieldSpec, value: i64) -> Vec<cordis_rs::ValidationError> {
        let mut map = BTreeMap::new();
        map.insert(spec.name.clone(), ConfigValue::Integer(value));
        match validate_config(&[spec], &ConfigValue::Object(map)) {
            Ok(_) => Vec::new(),
            Err(errors) => errors,
        }
    }

    // Beyond 2^53, casting to f64 would collapse distinct values: 2^53+1
    // becomes 2^53 and would pass a max bound of 2^53 (swarm review R1-AR03).
    let spec = FieldSpec::new("big", FieldType::Integer)
        .range_int(9_007_199_254_740_992, 9_007_199_254_740_993);

    assert!(run(spec.clone(), 9_007_199_254_740_992).is_empty());
    assert!(run(spec.clone(), 9_007_199_254_740_993).is_empty());
    let errors = run(spec, 9_007_199_254_740_994);
    assert!(
        errors.iter().any(|error| matches!(
            error.reason,
            ValidationReason::IntegerOutOfRange {
                actual: 9_007_199_254_740_994,
                ..
            }
        )),
        "integer bounds must keep exact i64 values in diagnostics: {errors:?}"
    );

    // Existing f64 `range()` still works for Integer fields (backward compat).
    let legacy = FieldSpec::new("small", FieldType::Integer).range(1.0, 5.0);
    assert!(run(legacy.clone(), 3).is_empty());
    assert!(!run(legacy, 9).is_empty());
}

#[test]
#[should_panic(expected = "range min must not exceed max")]
fn field_spec_range_rejects_inverted_bounds() {
    use cordis_rs::{FieldSpec, FieldType};
    let _ = FieldSpec::new("bad", FieldType::Number).range(10.0, 1.0);
}

#[test]
#[should_panic(expected = "range_int min must not exceed max")]
fn field_spec_range_int_rejects_inverted_bounds() {
    use cordis_rs::{FieldSpec, FieldType};
    let _ = FieldSpec::new("bad", FieldType::Integer).range_int(10, 1);
}

#[test]
#[should_panic(expected = "min must not be NaN")]
fn field_spec_min_rejects_nan() {
    use cordis_rs::{FieldSpec, FieldType};
    let _ = FieldSpec::new("bad", FieldType::Number).min(f64::NAN);
}

#[test]
#[should_panic(expected = "max must not be NaN")]
fn field_spec_max_rejects_nan() {
    use cordis_rs::{FieldSpec, FieldType};
    let _ = FieldSpec::new("bad", FieldType::Number).max(f64::NAN);
}

#[test]
#[should_panic(expected = "min must not exceed the configured max")]
fn field_spec_max_then_min_rejects_reversed_order() {
    use cordis_rs::{FieldSpec, FieldType};
    let _ = FieldSpec::new("bad", FieldType::Number).max(5.0).min(10.0);
}

#[test]
#[should_panic(expected = "max_int must not be below the configured min_int")]
fn field_spec_min_int_then_max_int_rejects_reversed_order() {
    use cordis_rs::{FieldSpec, FieldType};
    let _ = FieldSpec::new("bad", FieldType::Integer)
        .min_int(10)
        .max_int(5);
}

#[test]
fn invalid_default_value_is_rejected_by_validation() {
    use cordis_rs::{ConfigValue, FieldSpec, FieldType, validate_config};

    // A String default on an Integer field must not silently become the
    // field's value when the key is absent (swarm review R7-IV09).
    let schema = vec![
        FieldSpec::new("count", FieldType::Integer)
            .with_default(ConfigValue::String("not-an-int".into())),
    ];
    let raw = ConfigValue::Object(Default::default());
    assert!(validate_config(&schema, &raw).is_err());

    // A valid default on a matching field still works.
    let ok_schema =
        vec![FieldSpec::new("count", FieldType::Integer).with_default(ConfigValue::Integer(3))];
    let validated = validate_config(&ok_schema, &raw).unwrap();
    assert_eq!(
        validated.as_object().unwrap()["count"],
        ConfigValue::Integer(3)
    );
}

#[test]
fn validate_with_warnings_reports_undeclared_keys() {
    use cordis_rs::{ConfigValue, FieldSpec, FieldType, validate_with_warnings};

    let schema = vec![
        FieldSpec::new("known", FieldType::String).with_default(ConfigValue::String("ok".into())),
    ];
    let raw = ConfigValue::Object(
        [
            ("known".to_string(), ConfigValue::String("v".into())),
            ("typo".to_string(), ConfigValue::Integer(1)),
        ]
        .into_iter()
        .collect(),
    );

    let (validated, warnings) = validate_with_warnings(&schema, &raw).unwrap();
    assert_eq!(
        validated.as_object().unwrap()["known"],
        ConfigValue::String("v".into())
    );
    assert_eq!(warnings, vec!["undeclared config key: typo"]);
}

#[test]
fn validate_with_warnings_reports_nested_undeclared_keys() {
    use cordis_rs::{ConfigValue, FieldSpec, FieldType, validate_with_warnings};

    let schema = vec![
        FieldSpec::new("outer", FieldType::Object)
            .fields(vec![FieldSpec::new("inner", FieldType::String)]),
    ];
    let raw = ConfigValue::Object(
        [(
            "outer".to_string(),
            ConfigValue::Object(
                [
                    ("inner".to_string(), ConfigValue::String("ok".into())),
                    ("typo".to_string(), ConfigValue::Integer(1)),
                ]
                .into_iter()
                .collect(),
            ),
        )]
        .into_iter()
        .collect(),
    );

    let (_validated, warnings) = validate_with_warnings(&schema, &raw).unwrap();
    assert_eq!(warnings, vec!["undeclared config key: typo"]);

    // Regression: SystemPrompt::interpolate must be single-pass (no double-interpolation).
    {
        use cordis_rs::core_services::{AssembleContext, PromptSection, SystemPrompt};
        use std::collections::BTreeMap;

        let sp = SystemPrompt::new();
        let _ = sp
            .section(PromptSection::new("s", 0, "A={{a}} B={{b}} U={{unknown}}"))
            .unwrap();
        let mut variables = BTreeMap::new();
        variables.insert("a".to_string(), "{{b}}".to_string());
        variables.insert("b".to_string(), "SECRET".to_string());
        let out = sp.assemble(&AssembleContext { variables }).unwrap();
        assert_eq!(out.text, "A={{b}} B=SECRET U={{unknown}}");
    }

    // Regression: EventLogReporter VecDeque ring buffer preserves newest max_events and dropped count.
    {
        use cordis_rs::core_services::{EventLogOptions, EventLogReporter};
        use std::collections::HashMap;

        let reporter = EventLogReporter::new(
            "ring",
            EventLogOptions {
                max_events: 3,
                batch_size: 2,
            },
        );
        for i in 1..=5 {
            reporter.record(format!("ev{i}"), HashMap::new()).unwrap();
        }
        assert_eq!(reporter.dropped(), 2);
        let names: Vec<String> = reporter.events().into_iter().map(|e| e.name).collect();
        assert_eq!(names, vec!["ev3", "ev4", "ev5"]);
        assert_eq!(reporter.events_with_timestamps().len(), 3);
    }
}
