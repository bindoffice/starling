use super::*;

#[derive(Default)]
pub(super) struct ScriptSeen {
    engine: bool,
    module: bool,
    handler: bool,
    phase: bool,
    timeout: bool,
    operation_limit: bool,
    request_body_max: bool,
    response_body_max: bool,
    max_instances: bool,
    isolation: bool,
}

pub(super) fn try_apply_script_http_directive(
    directive: &Directive,
    context: &mut EffectiveConfig,
    seen: &mut ScriptSeen,
) -> ConfigResult<bool> {
    match directive.name.as_str() {
        "script_engine" => {
            reject_duplicate(directive, &mut seen.engine)?;
            context.script.engine = parse_flag(directive, "script_engine")?;
        }
        "script_module"
        | "script_handler"
        | "script_phase"
        | "script_timeout"
        | "script_operation_limit"
        | "script_request_body_max"
        | "script_response_body_max"
        | "script_max_instances"
        | "script_isolation" => {
            return Err(ConfigError::at(
                directive.location.clone(),
                format!(
                    "\"{}\" directive is only allowed in server or location context",
                    directive.name
                ),
            ));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(super) fn try_apply_script_scope_directive(
    directive: &Directive,
    context: &mut EffectiveConfig,
    prefix: &Path,
    seen: &mut ScriptSeen,
) -> ConfigResult<bool> {
    match directive.name.as_str() {
        "script_module" => {
            reject_duplicate(directive, &mut seen.module)?;
            validate_no_block(directive)?;
            let path = resolve_path(prefix, one_arg(directive)?);
            match crate::script::load_module(&path) {
                Ok(module) => context.script.install_plugin(path, module),
                Err(error) => {
                    return Err(ConfigError::at(
                        directive.location.clone(),
                        error.to_string(),
                    ));
                }
            }
        }
        "script_handler" => {
            reject_duplicate(directive, &mut seen.handler)?;
            validate_no_block(directive)?;
            let handler = one_arg(directive)?;
            if !is_script_identifier(handler) {
                return Err(invalid_value(
                    directive,
                    "must be a JavaScript/Rhai identifier",
                ));
            }
            context.script.handler = handler.to_owned();
        }
        "script_phase" => {
            reject_duplicate(directive, &mut seen.phase)?;
            validate_no_block(directive)?;
            context.script.phase = match one_arg(directive)? {
                "content" => ScriptPhase::Content,
                value => {
                    return Err(ConfigError::at(
                        directive.location.clone(),
                        format!(
                            "unsupported value \"{value}\" in \"script_phase\" directive; only \"content\" is implemented"
                        ),
                    ));
                }
            };
        }
        "script_timeout" => {
            reject_duplicate(directive, &mut seen.timeout)?;
            validate_no_block(directive)?;
            let timeout = parse_duration(one_arg(directive)?, &directive.location)?;
            if timeout.is_zero() {
                return Err(invalid_value(directive, "must be greater than zero"));
            }
            context.script.timeout = timeout;
        }
        "script_operation_limit" => {
            reject_duplicate(directive, &mut seen.operation_limit)?;
            validate_no_block(directive)?;
            let value = one_arg(directive)?.parse::<u64>().map_err(|_| {
                ConfigError::at(
                    directive.location.clone(),
                    "invalid value in \"script_operation_limit\" directive",
                )
            })?;
            if value == 0 {
                return Err(invalid_value(directive, "must be greater than zero"));
            }
            context.script.operation_limit = value;
        }
        "script_request_body_max" => {
            reject_duplicate(directive, &mut seen.request_body_max)?;
            validate_no_block(directive)?;
            let size = parse_size(one_arg(directive)?, &directive.location)?;
            if size == 0 || size > i32::MAX as u64 {
                return Err(invalid_value(directive, "must be between 1 byte and 2 GiB"));
            }
            context.script.request_body_max = size;
        }
        "script_response_body_max" => {
            reject_duplicate(directive, &mut seen.response_body_max)?;
            validate_no_block(directive)?;
            let size = parse_size(one_arg(directive)?, &directive.location)?;
            if size == 0 || size > i32::MAX as u64 {
                return Err(invalid_value(directive, "must be between 1 byte and 2 GiB"));
            }
            context.script.response_body_max = size;
        }
        "script_max_instances" => {
            reject_duplicate(directive, &mut seen.max_instances)?;
            validate_no_block(directive)?;
            let value = one_arg(directive)?.parse::<usize>().map_err(|_| {
                ConfigError::at(
                    directive.location.clone(),
                    "invalid value in \"script_max_instances\" directive",
                )
            })?;
            if !(1..=65_536).contains(&value) {
                return Err(invalid_value(directive, "must be between 1 and 65536"));
            }
            context.script.set_max_instances(value);
        }
        "script_isolation" => {
            reject_duplicate(directive, &mut seen.isolation)?;
            validate_no_block(directive)?;
            context.script.isolation = match one_arg(directive)? {
                "in-process" => ScriptIsolation::InProcess,
                "process" => {
                    return Err(ConfigError::at(
                        directive.location.clone(),
                        "\"script_isolation process\" is not implemented yet",
                    ));
                }
                value => {
                    return Err(ConfigError::at(
                        directive.location.clone(),
                        format!("invalid value \"{value}\" in \"script_isolation\" directive"),
                    ));
                }
            };
        }
        "script_engine" => {
            return Err(ConfigError::at(
                directive.location.clone(),
                "\"script_engine\" directive is only allowed in http context",
            ));
        }
        _ => return Ok(false),
    }
    Ok(true)
}

pub(in crate::config::compile) fn validate_script_config(
    context: &EffectiveConfig,
    location: &SourceLocation,
) -> ConfigResult<()> {
    let Some(plugin) = &context.script.plugin else {
        return Ok(());
    };
    if !context.script.engine {
        return Err(ConfigError::at(
            location.clone(),
            "\"script_module\" requires \"script_engine on\" in http context",
        ));
    }
    if context.script.phase != ScriptPhase::Content {
        return Err(ConfigError::at(
            location.clone(),
            "only \"script_phase content\" is implemented",
        ));
    }
    if context.script.isolation != ScriptIsolation::InProcess {
        return Err(ConfigError::at(
            location.clone(),
            "only \"script_isolation in-process\" is implemented",
        ));
    }
    let conflict = if context.proxy_pass.is_some() {
        Some("proxy_pass")
    } else if context.grpc.pass.is_some() {
        Some("grpc_pass")
    } else if context.fastcgi_pass.is_some() {
        Some("fastcgi_pass")
    } else if context.uwsgi_pass.is_some() {
        Some("uwsgi_pass")
    } else if context.scgi_pass.is_some() {
        Some("scgi_pass")
    } else if context.memcached_pass.is_some() {
        Some("memcached_pass")
    } else if context.tunnel.pass.is_some() {
        Some("tunnel_pass")
    } else if context.wasm.has_plugin() {
        Some("wasm_module")
    } else if context.stub_status {
        Some("stub_status")
    } else if !context.dav.methods.is_empty() {
        Some("dav_methods")
    } else if context.empty_gif {
        Some("empty_gif")
    } else if context.flv {
        Some("flv")
    } else {
        None
    };
    if let Some(conflict) = conflict {
        return Err(ConfigError::at(
            location.clone(),
            format!(
                "\"script_module\" for {} conflicts with \"{conflict}\"",
                plugin.path.display()
            ),
        ));
    }
    Ok(())
}

fn is_script_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first == '$' || first.is_ascii_alphabetic())
        && chars.all(|ch| ch == '_' || ch == '$' || ch.is_ascii_alphanumeric())
}

fn reject_duplicate(directive: &Directive, seen: &mut bool) -> ConfigResult<()> {
    if *seen {
        return Err(ConfigError::at(
            directive.location.clone(),
            format!("\"{}\" directive is duplicate", directive.name),
        ));
    }
    *seen = true;
    Ok(())
}

fn invalid_value(directive: &Directive, message: &str) -> ConfigError {
    ConfigError::at(
        directive.location.clone(),
        format!(
            "invalid value in \"{}\" directive: {message}",
            directive.name
        ),
    )
}
