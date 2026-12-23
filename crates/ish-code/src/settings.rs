//! The harness settings record: `ish code settings --format json`.
//!
//! One JSON document describing what a run with the given flags and variables will do: the preset, the prompt and its
//! hash, the tool list with schemas, the model wire, every default with its value, network use and the trajectory
//! format. Each entry carries the place in this repository that defines it. Internally a place is a file plus a marker
//! string; the record prints it as `file:line`, found by searching the file's embedded text for the marker (the files
//! are listed in `settings_sources.txt`, so the binary needs no source tree). An entry whose marker is not found is
//! printed with `"source": null`.

use crate::agent::CodingAgent;
use crate::cli::{Options, VERSION};
use crate::config::{KeySource, RunSettings};
use crate::credentials::Place as Stored;
use ish_data_plane::crypto::hash_sha256;
use ish_engine::presets::{
    resolved_configuration, Preset, ToolToggles, CODING_TOOLS, READ_ONLY_TOOLS,
};
use ish_models::ModelBackend;
use serde_json::{json, Map, Value};

include!(concat!(env!("OUT_DIR"), "/embedded_sources.rs"));

/// Where an entry is defined: candidates are tried in order; the first whose marker is found wins. `after` names a
/// line the search starts from (for example the `Default` impl that holds a field's default).
#[derive(Clone, Copy)]
pub struct Place {
    pub file: &'static str,
    pub marker: &'static str,
    pub after: Option<&'static str>,
}

/// `file:line` of the first line holding `marker` (after `after`, when given) in the embedded `file`.
pub fn resolve_place(place: &Place) -> Option<String> {
    let (_, text) = EMBEDDED_SOURCES
        .iter()
        .find(|(file, _)| *file == place.file)?;
    let mut started = place.after.is_none();
    for (index, line) in text.lines().enumerate() {
        if !started {
            started = line.contains(place.after.unwrap_or(""));
            continue;
        }
        if line.contains(place.marker) {
            return Some(format!("{}:{}", place.file, index + 1));
        }
    }
    None
}

const CODE_CONFIG: &str = "crates/ish-code/src/config.rs";
const CODE_AGENT: &str = "crates/ish-code/src/agent.rs";
const CODE_HEADLESS: &str = "crates/ish-code/src/headless.rs";
const CODE_MODEL: &str = "crates/ish-code/src/model.rs";
const ENGINE_ATIF: &str = "crates/ish-engine/src/atif.rs";
const MODEL_SETTINGS: &str = "crates/ish-models/src/settings.rs";
const MODEL_TRANSPORT: &str = "crates/ish-models/src/transport.rs";
const ENGINE_AGENT_PRESETS: &str = "crates/ish-engine/src/agent_presets.rs";
const ENGINE_PRESETS: &str = "crates/ish-engine/src/presets.rs";

fn own(file: &'static str, marker: &'static str) -> Vec<Place> {
    vec![Place {
        file,
        marker,
        after: None,
    }]
}

struct Entry {
    name: &'static str,
    value: Value,
    places: Vec<Place>,
}

/// Where the provider key comes from, never the key.
fn key_source(source: Option<&KeySource>) -> Value {
    match source {
        None => Value::Null,
        Some(KeySource::Variable(name)) => json!({"kind": "variable", "name": name}),
        Some(KeySource::Stored(Stored::System(name))) => json!({"kind": "system", "name": name}),
        Some(KeySource::Stored(Stored::File(path))) => {
            json!({"kind": "file", "path": path.display().to_string()})
        }
    }
}

fn entries(options: &Options, s: &RunSettings, agent: &CodingAgent) -> Vec<Entry> {
    let runner = agent.runner();
    let config = &runner.config;
    let mut tool_names: Vec<String> = runner.tools.keys().cloned().collect();
    tool_names.sort();
    let limit = |value: Value, source: crate::config::LimitSource| json!({"value": value, "source": source.name()});
    let mut out = vec![
        Entry {
            name: "preset",
            value: json!("coding"),
            places: own(CODE_AGENT, "ish-setting: preset"),
        },
        Entry {
            name: "version",
            value: json!(VERSION),
            places: own("crates/ish-code/src/cli.rs", "pub const VERSION"),
        },
        Entry {
            name: "headless",
            value: json!({"prompts": false, "approvals": false, "tools_auto_run": true, "mention_expansion": false}),
            places: own(CODE_HEADLESS, "ish-setting: headless"),
        },
        Entry {
            name: "mode",
            value: json!(options.mode),
            places: own("crates/ish-code/src/cli.rs", "mode: \"auto\".into()"),
        },
        Entry {
            name: "tools",
            value: json!(tool_names),
            places: own(CODE_AGENT, "ish-setting: tools"),
        },
        Entry {
            name: "optional_tools",
            value: json!({"planner": options.planner, "subagents": options.subagents, "skills": options.skills, "context": options.context_tools}),
            places: own(CODE_AGENT, "ish-setting: optional_tools"),
        },
        Entry {
            name: "wire_api",
            value: json!(s.provider_api.name()),
            places: own(CODE_CONFIG, "ish-setting: wire_api"),
        },
        Entry {
            name: "model",
            value: json!({"id": s.model, "passed_as_given": true}),
            places: own(CODE_MODEL, "ish-setting: model"),
        },
        Entry {
            name: "base_url",
            // As the model layer shows a URL: no user, password, query or fragment.
            value: json!(ish_data_plane::http_wire::redact_url(&s.base_url)),
            places: own(CODE_CONFIG, "ish-setting: base_url"),
        },
        Entry {
            name: "api_key_env",
            value: json!(s.api_key_env),
            places: own(CODE_CONFIG, "ish-setting: api_key_env"),
        },
        Entry {
            name: "effort",
            value: json!(s.effort),
            places: own(CODE_CONFIG, "ish-setting: effort"),
        },
        Entry {
            name: "models",
            value: json!(s.models),
            places: own(CODE_CONFIG, "ish-setting: models"),
        },
        Entry {
            name: "key_source",
            value: key_source(s.key_source.as_ref()),
            places: own(CODE_CONFIG, "ish-setting: key_source"),
        },
        Entry {
            name: "temperature",
            value: json!(crate::model::SENT_TEMPERATURE),
            places: own(CODE_MODEL, "ish-setting: temperature"),
        },
        Entry {
            name: "context_window",
            value: limit(json!(s.context_window), s.context_window_source),
            places: own(CODE_CONFIG, "ish-setting: context_window"),
        },
        Entry {
            name: "max_output_tokens",
            value: limit(json!(s.max_output_tokens), s.max_output_tokens_source),
            places: own(CODE_CONFIG, "ish-setting: max_output_tokens"),
        },
        Entry {
            name: "images",
            value: limit(json!(s.images), s.images_source),
            places: own(CODE_CONFIG, "ish-setting: images"),
        },
        Entry {
            name: "isolated",
            value: json!(s.isolated),
            places: own(CODE_CONFIG, "ish-setting: isolated"),
        },
        Entry {
            name: "sandbox",
            value: json!({"mode": crate::cli::sandbox_mode(options, s), "image": s.container.as_ref().map(|container| &container.image), "enforced": agent.sandbox_warning.is_none() && crate::cli::sandbox_mode(options, s) != ish_caps::confine::SandboxMode::Off}),
            places: own(CODE_CONFIG, "ish-setting: sandbox"),
        },
        Entry {
            name: "config_dir",
            value: json!(s.config_dir.as_ref().map(|p| p.display().to_string())),
            places: own(CODE_HEADLESS, "ish-setting: config_dir"),
        },
        Entry {
            name: "network",
            value: json!({"model_endpoint": ish_data_plane::http_wire::redact_url(&s.base_url), "telemetry": false, "update_check": false, "catalog_fetch": false, "web_tools": false, "shell_commands": if matches!(crate::cli::sandbox_mode(options, s), ish_caps::confine::SandboxMode::Workspace | ish_caps::confine::SandboxMode::Container) && agent.sandbox_warning.is_none() { "refused" } else { "follow the host's network policy" }}),
            places: own(CODE_HEADLESS, "ish-setting: network"),
        },
        Entry {
            name: "trajectory",
            value: json!({"format": ish_engine::atif::SCHEMA_VERSION, "path": s.trajectory.as_ref().map(|p| p.display().to_string())}),
            places: own(ENGINE_ATIF, "pub const SCHEMA_VERSION"),
        },
        Entry {
            name: "log_dir",
            value: json!(s.log_dir.as_ref().map(|p| p.display().to_string())),
            places: own(CODE_HEADLESS, "ish-setting: log_dir"),
        },
        Entry {
            name: "result",
            value: json!({"json_mode": "stdout, one line", "text_mode": "<log dir>/result.json, else the last stderr line"}),
            places: own(CODE_HEADLESS, "ish-setting: result"),
        },
        Entry {
            name: "exit_status",
            value: json!({"0": "finished, any stop reason", "1": "the run failed for another reason: a tool, the --db store, a budget or guardrail stop", "2": "bad configuration or usage", "3": "provider failure after retries", "4": "context_overflow", "130": "interrupted by a signal"}),
            places: own(CODE_HEADLESS, "ish-setting: exit_status"),
        },
        Entry {
            name: "max_turns",
            value: json!(options.max_turns),
            places: own(CODE_AGENT, "ish-setting: max_turns"),
        },
    ];
    // What the model's requests use, as the model resolves it.
    if let Some(model) = crate::model::provider_model(s)
        .settings()
        .into_iter()
        .next()
    {
        for (name, value, places) in [
            (
                "retries",
                json!(model.retries),
                own(MODEL_TRANSPORT, "pub const DEFAULT_RETRY_ATTEMPTS"),
            ),
            (
                "timeouts",
                json!(model.timeouts),
                own(MODEL_TRANSPORT, "pub const DEFAULT_CONNECT_TIMEOUT_SECONDS"),
            ),
            (
                "preserve_thinking",
                json!(model.preserve_thinking),
                own(MODEL_SETTINGS, "pub preserve_thinking"),
            ),
            (
                "parallel_tool_calls",
                json!(model.parallel_tool_calls),
                own(MODEL_SETTINGS, "pub parallel_tool_calls"),
            ),
            (
                "image_limits",
                json!(model.image_limits),
                own(MODEL_SETTINGS, "pub image_limits"),
            ),
        ] {
            out.push(Entry {
                name,
                value,
                places,
            });
        }
    }
    // The preset's resolved configuration and the engine defaults of this run, each with the line that defines it.
    let toggles = ToolToggles {
        planner: options.planner,
        subagents: options.subagents,
        skills: options.skills,
        context: options.context_tools,
        ..ToolToggles::default()
    };
    let resolved = resolved_configuration(
        Preset::Coding,
        options.mode == "readonly",
        s.isolated,
        &toggles,
    );
    let engine_marker = |marker: &'static str| {
        vec![Place {
            file: ENGINE_AGENT_PRESETS,
            marker,
            after: None,
        }]
    };
    let preset_place = |key: &'static str| {
        vec![Place {
            file: ENGINE_PRESETS,
            marker: key,
            after: Some("pub fn resolved_configuration"),
        }]
    };
    for (name, marker) in [
        ("shell", "\"shell\":"),
        ("output_cap", "\"output_cap\":"),
        (
            "absolute_paths_outside_workspace",
            "\"absolute_paths_outside_workspace\":",
        ),
        ("keep_background_on_exit", "\"keep_background_on_exit\":"),
        ("stuck_guard", "\"stuck_guard\":"),
    ] {
        out.push(Entry {
            name,
            value: resolved[name].clone(),
            places: preset_place(marker),
        });
    }
    out.push(Entry {
        name: "system_prompt_source",
        value: json!("ish_engine::presets::CODING_SYSTEM_PROMPT, then the workspace instruction files (presets::WORKSPACE_INSTRUCTION_FILES), verbatim"),
        places: vec![Place { file: ENGINE_PRESETS, marker: "pub const CODING_SYSTEM_PROMPT", after: None }],
    });
    out.push(Entry {
        name: "preset_tools",
        value: json!({"coding": CODING_TOOLS, "read_only": READ_ONLY_TOOLS}),
        places: vec![Place {
            file: ENGINE_PRESETS,
            marker: "pub const CODING_TOOLS",
            after: None,
        }],
    });
    out.push(Entry {
        name: "compaction",
        value: json!({"on": config.compaction, "ceiling": config.compaction_ceiling}),
        places: engine_marker("ish-setting: compaction"),
    });
    out.push(Entry {
        name: "finish_gate",
        value: json!(config.finish_gate),
        places: engine_marker("ish-setting: finish_gate"),
    });
    out.push(Entry {
        name: "circuit_breaker",
        value: json!({"enabled": config.enable_circuit_breaker, "threshold": config.circuit_breaker_threshold}),
        places: engine_marker("ish-setting: enable_circuit_breaker"),
    });
    out.push(Entry {
        name: "context_window_tokens",
        value: json!(config.context_window_tokens),
        places: engine_marker("ish-setting: context_window_tokens"),
    });
    out.push(Entry {
        name: "context_max_output_tokens",
        value: json!(config.context_max_output_tokens),
        places: engine_marker("ish-setting: context_max_output_tokens"),
    });
    out.push(Entry {
        name: "tool_toggles",
        value: json!({"ls": toggles.ls, "eval_code": toggles.eval_code, "delete": toggles.delete, "planner": toggles.planner, "subagents": toggles.subagents, "skills": toggles.skills, "grep": toggles.grep, "glob": toggles.glob, "context": toggles.context}),
        places: engine_marker("ish-setting: tool_toggles"),
    });
    out
}

/// Builds the record for one invocation.
pub fn record(options: &Options, settings: &RunSettings, agent: &CodingAgent) -> Value {
    let prompt = agent.system_prompt().to_string();
    let runner = agent.runner();
    let mut tools: Vec<(String, Value)> = runner
        .tools
        .values()
        .map(|tool| {
            (
                tool.name().to_string(),
                json!({"name": tool.name(), "description": tool.description(), "parameters": tool.schema_json()}),
            )
        })
        .collect();
    tools.sort_by(|a, b| a.0.cmp(&b.0));
    let mut list = Vec::new();
    for entry in entries(options, settings, agent) {
        let source = entry.places.iter().find_map(resolve_place);
        let mut object = Map::new();
        object.insert("name".into(), json!(entry.name));
        object.insert("value".into(), entry.value);
        object.insert("source".into(), json!(source));
        list.push(Value::Object(object));
    }
    json!({
        "record_version": 1,
        "harness": {"name": "ish code", "version": VERSION},
        "prompt": {"sha256": hash_sha256(prompt.as_bytes()), "text": prompt},
        "tools": tools.into_iter().map(|(_, tool)| tool).collect::<Vec<_>>(),
        "settings": list,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_resolve_to_a_line_holding_the_marker() {
        let place = Place {
            file: CODE_CONFIG,
            marker: "ish-setting: wire_api",
            after: None,
        };
        let source = resolve_place(&place).expect("marker found");
        let (file, line) = source.rsplit_once(':').unwrap();
        let line: usize = line.parse().unwrap();
        let text = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join(file),
        )
        .unwrap();
        assert!(text.lines().nth(line - 1).unwrap().contains(place.marker));
    }
}
