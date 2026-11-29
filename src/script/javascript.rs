use std::collections::HashSet;
use std::time::Instant;

use boa_engine::{Context, JsError, JsValue, JsVariant, Script, Source, js_string};
use serde_json::Value;

use super::{
    MAX_SCRIPT_VALUE_DEPTH, ScriptError, ScriptErrorKind, ScriptLimits, limit_error, runtime_error,
};

pub(super) fn validate(source: &str) -> Result<(), String> {
    let mut context = Context::default();
    Script::parse(Source::from_bytes(source), None, &mut context)
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub(super) fn execute(
    source: &str,
    handler: &str,
    request: Value,
    limits: ScriptLimits,
    deadline: Instant,
) -> Result<Value, ScriptError> {
    if Instant::now() >= deadline {
        return Err(timeout_error());
    }
    let mut context = Context::default();
    let runtime_limits = context.runtime_limits_mut();
    runtime_limits.set_loop_iteration_limit(limits.operation_limit);
    runtime_limits.set_recursion_limit(128);
    runtime_limits.set_stack_size_limit(4096);

    let script = Script::parse(Source::from_bytes(source), None, &mut context)
        .map_err(|error| ScriptError::new(ScriptErrorKind::Compile, error.to_string()))?;
    script
        .evaluate(&mut context)
        .map_err(|error| classify_runtime_error("JavaScript execution failed", error))?;
    if Instant::now() >= deadline {
        return Err(timeout_error());
    }

    let request = JsValue::from_json(&request, &mut context)
        .map_err(|error| runtime_error(format!("cannot build request object: {error}")))?;
    let function = context
        .global_object()
        .get(js_string!(handler), &mut context)
        .map_err(|error| runtime_error(format!("cannot read handler {handler}: {error}")))?;
    let function = function.as_callable().ok_or_else(|| {
        runtime_error(format!(
            "JavaScript script does not define callable function {handler}"
        ))
    })?;
    let result = function
        .call(&JsValue::undefined(), &[request], &mut context)
        .map_err(|error| classify_runtime_error("JavaScript handler failed", error))?;
    if Instant::now() >= deadline {
        return Err(timeout_error());
    }
    ensure_json_depth(&result, &mut context, 0, &mut HashSet::new())?;
    result
        .to_json(&mut context)
        .map_err(|error| runtime_error(format!("cannot convert handler result: {error}")))?
        .ok_or_else(|| runtime_error("JavaScript handler returned undefined"))
}

fn ensure_json_depth(
    value: &JsValue,
    context: &mut Context,
    depth: usize,
    seen: &mut HashSet<boa_engine::object::JsObject>,
) -> Result<(), ScriptError> {
    if depth > MAX_SCRIPT_VALUE_DEPTH {
        return Err(runtime_error(format!(
            "handler result exceeds the maximum nesting depth of {MAX_SCRIPT_VALUE_DEPTH}"
        )));
    }
    let JsVariant::Object(object) = value.variant() else {
        return Ok(());
    };
    if !seen.insert(object.clone()) {
        return Ok(());
    }
    let keys = object
        .own_property_keys(context)
        .map_err(|error| runtime_error(format!("cannot inspect handler result: {error}")))?;
    let values = {
        let properties = object.borrow();
        keys.into_iter()
            .filter_map(|key| {
                properties
                    .properties()
                    .get(&key)
                    .and_then(|property| property.value().cloned())
            })
            .collect::<Vec<_>>()
    };
    for value in values {
        ensure_json_depth(&value, context, depth + 1, seen)?;
    }
    seen.remove(&object);
    Ok(())
}

fn timeout_error() -> ScriptError {
    ScriptError::new(
        ScriptErrorKind::Timeout,
        "JavaScript execution exceeded the configured timeout",
    )
}

fn classify_runtime_error(action: &str, error: JsError) -> ScriptError {
    let message = format!("{action}: {error}");
    if message.contains("maximum number of iteration loops")
        || message.contains("maximum recursion")
        || message.contains("stack size")
    {
        limit_error(message)
    } else {
        runtime_error(message)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn rejects_handler_results_beyond_the_json_depth_limit() {
        let mut value = json!(null);
        for _ in 0..=MAX_SCRIPT_VALUE_DEPTH {
            value = json!({ "next": value });
        }
        let mut context = Context::default();
        let value = JsValue::from_json(&value, &mut context).unwrap();
        let error = ensure_json_depth(&value, &mut context, 0, &mut HashSet::new()).unwrap_err();
        assert!(error.message().contains("maximum nesting depth"));
    }
}
