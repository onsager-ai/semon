use serde_json::Value;

/// Validate the vocabulary used by the analytics reference schemas.
pub(crate) fn matches_schema(value: &Value, schema: &Value, root: &Value) -> bool {
    schema
        .as_object()
        .unwrap()
        .iter()
        .all(|(key, rule)| match key.as_str() {
            "$schema" | "title" | "$defs" => true,
            "$ref" => matches_schema(
                value,
                root.pointer(rule.as_str().unwrap().strip_prefix('#').unwrap())
                    .unwrap(),
                root,
            ),
            "anyOf" => rule
                .as_array()
                .unwrap()
                .iter()
                .any(|schema| matches_schema(value, schema, root)),
            "const" => value == rule,
            "enum" => rule.as_array().unwrap().contains(value),
            "type" => {
                let has_type = |kind: &Value| match kind.as_str().unwrap() {
                    "object" => value.is_object(),
                    "array" => value.is_array(),
                    "string" => value.is_string(),
                    "number" => value.is_number(),
                    "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
                    "boolean" => value.is_boolean(),
                    "null" => value.is_null(),
                    kind => panic!("unsupported schema type {kind}"),
                };
                rule.as_array()
                    .map_or_else(|| has_type(rule), |kinds| kinds.iter().any(has_type))
            }
            "required" => rule
                .as_array()
                .unwrap()
                .iter()
                .all(|key| value.get(key.as_str().unwrap()).is_some()),
            "properties" => rule.as_object().unwrap().iter().all(|(key, schema)| {
                value
                    .get(key)
                    .is_none_or(|item| matches_schema(item, schema, root))
            }),
            "additionalProperties" if rule == false => value.as_object().is_none_or(|object| {
                object
                    .keys()
                    .all(|key| schema["properties"].get(key).is_some())
            }),
            "additionalProperties" if rule.is_object() => value.as_object().is_none_or(|object| {
                object.iter().all(|(key, item)| {
                    schema["properties"].get(key).is_some() || matches_schema(item, rule, root)
                })
            }),
            "items" => value
                .as_array()
                .is_none_or(|items| items.iter().all(|item| matches_schema(item, rule, root))),
            "minimum" => value.as_f64().is_none_or(|v| v >= rule.as_f64().unwrap()),
            "minItems" => value
                .as_array()
                .is_none_or(|v| v.len() as u64 >= rule.as_u64().unwrap()),
            "maxItems" => value
                .as_array()
                .is_none_or(|v| v.len() as u64 <= rule.as_u64().unwrap()),
            "pattern" if rule == "Z$" => value.as_str().unwrap().ends_with('Z'),
            "pattern" if rule == "^[a-z0-9]+(-[a-z0-9]+)*$" => {
                crate::analytics_t3_snapshots::valid_lane_slug(value.as_str().unwrap())
            }
            "pattern" if rule == "^[0-9a-f]{64}$" => {
                crate::analytics_spend_lane_daily::is_lane_map_digest(value.as_str().unwrap())
            }
            "maxLength" => value
                .as_str()
                .is_none_or(|s| s.chars().count() as u64 <= rule.as_u64().unwrap()),
            "format" if rule == "date" => {
                chrono::NaiveDate::parse_from_str(value.as_str().unwrap(), "%Y-%m-%d").is_ok()
            }
            "format" if rule == "date-time" => {
                chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).is_ok()
            }
            "format" if rule == "date" => {
                chrono::NaiveDate::parse_from_str(value.as_str().unwrap(), "%Y-%m-%d").is_ok()
            }
            _ => panic!("unsupported schema assertion {key}={rule}"),
        })
}
