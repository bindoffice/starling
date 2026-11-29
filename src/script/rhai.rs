use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use rhai::{AST, Array, Dynamic, Engine, EvalAltResult, INT, Map, Scope};
use serde_json::{Map as JsonMap, Number, Value};

use super::{
    MAX_SCRIPT_VALUE_DEPTH, ScriptError, ScriptErrorKind, ScriptLimits, limit_error, runtime_error,
};

pub(super) fn execute(
    ast: &AST,
    handler: &str,
    request: Value,
    limits: ScriptLimits,
    deadline: Instant,
) -> (Result<Value, ScriptError>, u64) {
    let operations = Arc::new(AtomicU64::new(0));
    let counter = operations.clone();
    let mut engine = Engine::new();
    engine
        .set_max_operations(limits.operation_limit)
        .set_max_call_levels(128)
        .set_max_expr_depths(64, 64)
        .set_max_string_size(limits.request_body_max.max(limits.response_body_max) as usize)
        .set_max_array_size(65_536)
        .set_max_map_size(65_536);
    engine.on_progress(move |count| {
        counter.store(count, Ordering::Relaxed);
        (Instant::now() >= deadline).then(|| Dynamic::from("script timeout"))
    });

    let result = (|| {
        let request = json_to_dynamic(&request, 0)?;
        let mut scope = Scope::new();
        let result: Dynamic = engine
            .call_fn(&mut scope, ast, handler, (request,))
            .map_err(|error| classify_error(&error, handler, deadline))?;
        dynamic_to_json(&result, 0)
    })();
    (result, operations.load(Ordering::Relaxed))
}

fn classify_error(error: &EvalAltResult, handler: &str, deadline: Instant) -> ScriptError {
    if Instant::now() >= deadline || matches!(error, EvalAltResult::ErrorTerminated(..)) {
        return ScriptError::new(
            ScriptErrorKind::Timeout,
            format!("Rhai handler {handler} exceeded the configured timeout"),
        );
    }
    if matches!(
        error,
        EvalAltResult::ErrorTooManyOperations(..)
            | EvalAltResult::ErrorTooManyVariables(..)
            | EvalAltResult::ErrorTooManyModules(..)
            | EvalAltResult::ErrorStackOverflow(..)
            | EvalAltResult::ErrorDataTooLarge(..)
    ) {
        return limit_error(format!(
            "Rhai handler {handler} exceeded a resource limit: {error}"
        ));
    }
    runtime_error(format!("Rhai handler {handler} failed: {error}"))
}

fn json_to_dynamic(value: &Value, depth: usize) -> Result<Dynamic, ScriptError> {
    if depth > MAX_SCRIPT_VALUE_DEPTH {
        return Err(runtime_error(format!(
            "request object exceeds the maximum nesting depth of {MAX_SCRIPT_VALUE_DEPTH}"
        )));
    }
    Ok(match value {
        Value::Null => Dynamic::UNIT,
        Value::Bool(value) => Dynamic::from_bool(*value),
        Value::Number(value) => {
            if let Some(value) = value.as_i64() {
                Dynamic::from_int(value as INT)
            } else if let Some(value) = value.as_f64() {
                Dynamic::from_float(value)
            } else {
                return Err(runtime_error(
                    "request number is outside Rhai's numeric range",
                ));
            }
        }
        Value::String(value) => Dynamic::from(value.clone()),
        Value::Array(values) => {
            let mut array = Array::with_capacity(values.len());
            for value in values {
                array.push(json_to_dynamic(value, depth + 1)?);
            }
            Dynamic::from_array(array)
        }
        Value::Object(values) => {
            let mut map = Map::new();
            for (key, value) in values {
                map.insert(key.as_str().into(), json_to_dynamic(value, depth + 1)?);
            }
            Dynamic::from_map(map)
        }
    })
}

fn dynamic_to_json(value: &Dynamic, depth: usize) -> Result<Value, ScriptError> {
    if depth > MAX_SCRIPT_VALUE_DEPTH {
        return Err(runtime_error(format!(
            "handler result exceeds the maximum nesting depth of {MAX_SCRIPT_VALUE_DEPTH}"
        )));
    }
    if value.is::<()>() {
        return Ok(Value::Null);
    }
    if let Ok(value) = value.as_bool() {
        return Ok(Value::Bool(value));
    }
    if let Ok(value) = value.as_int() {
        return Ok(Value::Number(Number::from(value)));
    }
    if let Ok(value) = value.as_float() {
        return Number::from_f64(value)
            .map(Value::Number)
            .ok_or_else(|| runtime_error("handler returned a non-finite number"));
    }
    if let Ok(value) = value.as_immutable_string_ref() {
        return Ok(Value::String(value.to_string()));
    }
    if value.is::<Array>() {
        let values = value.clone_cast::<Array>();
        let mut output = Vec::with_capacity(values.len());
        for value in &values {
            output.push(dynamic_to_json(value, depth + 1)?);
        }
        return Ok(Value::Array(output));
    }
    if value.is::<Map>() {
        let values = value.clone_cast::<Map>();
        let mut output = JsonMap::with_capacity(values.len());
        for (key, value) in &values {
            output.insert(key.to_string(), dynamic_to_json(value, depth + 1)?);
        }
        return Ok(Value::Object(output));
    }
    Err(runtime_error(format!(
        "handler returned an unsupported Rhai value of type {}",
        value.type_name()
    )))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn converts_json_round_trip() {
        let value = json!({
            "status": 200,
            "headers": [{"name": "X-Test", "value": "yes"}],
            "body": "hello"
        });
        let dynamic = json_to_dynamic(&value, 0).unwrap();
        assert_eq!(dynamic_to_json(&dynamic, 0).unwrap(), value);
    }
}
