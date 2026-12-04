//! Software-control operations for the local AI interface: symbols, Table and
//! Chart contents, acquisition, captures and configuration files.
//!
//! Every operation goes through the same code paths as the matching GUI
//! control. Nothing here flashes, resets, halts or writes target memory; the
//! only target access is the normal attach/detach of "连接"/"断开" and reading
//! variables during acquisition. Guarded variable writes stay in `ai_write`.

use super::MemRW3App;
use crate::model::VariablePool;
use crate::ui::chart_plugin::ChartPluginState;
use crate::ui::plugin::{MemRWPlugin, VariableCandidate};
use crate::ui::table_plugin::{Selector, TablePluginState};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Items per add/remove/enable request.
const MAX_ITEMS: usize = 64;
/// Chart curves added from one struct item.
const MAX_LEAVES_PER_ITEM: usize = 32;

/// Methods handled here; the transport allowlist is built from this list.
pub const CONTROL_METHODS: &[&str] = &[
    "search_symbols",
    "list_table",
    "add_variables",
    "remove_variables",
    "set_variables_enabled",
    "set_table_refresh",
    "set_curve",
    "clear_chart",
    "set_plugin_paused",
    "set_acquisition",
    "connect",
    "disconnect",
    "delete_captures",
    "save_captures",
    "load_config",
    "save_config",
    "load_elf",
];

struct Item {
    id: Option<usize>,
    path: Option<String>,
    label: String,
    comment: String,
}

impl Item {
    fn selector(&self) -> Selector<'_> {
        match (&self.path, self.id) {
            (Some(path), _) => Selector::Path(path),
            (None, Some(id)) => Selector::Id(id),
            (None, None) => unreachable!("items always carry an id or a path"),
        }
    }

    fn describe(&self) -> String {
        self.path
            .clone()
            .unwrap_or_else(|| format!("variable_id {}", self.id.unwrap_or_default()))
    }
}

fn text(value: Option<&Value>, name: &str, max: usize) -> Result<String, String> {
    match value {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(s)) if s.len() <= max => Ok(s.clone()),
        _ => Err(format!("{name} must be a string up to {max} bytes")),
    }
}

/// `items`: variable ids, full paths, or objects `{variable_id|path, label, comment}`.
fn items(args: &Value) -> Result<Vec<Item>, String> {
    let list = args
        .get("items")
        .and_then(Value::as_array)
        .ok_or("items must be an array")?;
    if list.is_empty() || list.len() > MAX_ITEMS {
        return Err(format!("items must contain 1..{MAX_ITEMS} entries"));
    }
    list.iter()
        .map(|entry| {
            let (id, path, label, comment) = match entry {
                Value::Number(_) => (entry.as_u64(), None, String::new(), String::new()),
                Value::String(path) => (None, Some(path.clone()), String::new(), String::new()),
                Value::Object(map) => (
                    map.get("variable_id").and_then(Value::as_u64),
                    map.get("path").and_then(Value::as_str).map(str::to_owned),
                    text(map.get("label"), "label", 256)?,
                    text(map.get("comment"), "comment", 1024)?,
                ),
                _ => return Err("each item must be an id, a path or an object".to_string()),
            };
            let id = id
                .map(|v| usize::try_from(v).map_err(|_| "variable_id too large".to_string()))
                .transpose()?;
            let path = path
                .map(|p| p.trim().to_owned())
                .filter(|p| !p.is_empty() && p.len() <= 512);
            if id.is_none() && path.is_none() {
                return Err("each item needs variable_id or path".into());
            }
            Ok(Item {
                id,
                path,
                label,
                comment,
            })
        })
        .collect()
}

fn flag(args: &Value, name: &str) -> Result<bool, String> {
    args.get(name)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{name} must be a boolean"))
}

fn target(args: &Value, name: &str, default: &str) -> Result<(bool, bool), String> {
    match args.get(name).and_then(Value::as_str).unwrap_or(default) {
        "table" => Ok((true, false)),
        "chart" => Ok((false, true)),
        "both" => Ok((true, true)),
        _ => Err(format!("{name} must be table, chart or both")),
    }
}

/// Absolute path with the given extension; refuses to replace a file unless asked.
fn output_path(args: &Value, extension: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(
        args.get("path")
            .and_then(Value::as_str)
            .ok_or("path is required")?,
    );
    if !path.is_absolute() {
        return Err("path must be absolute".into());
    }
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case(extension))
    {
        return Err(format!("path must end with .{extension}"));
    }
    if path.exists()
        && !args
            .get("overwrite")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    {
        return Err("file exists; pass overwrite=true to replace it".into());
    }
    Ok(path)
}

fn input_path(args: &Value) -> Result<PathBuf, String> {
    let path = PathBuf::from(
        args.get("path")
            .and_then(Value::as_str)
            .ok_or("path is required")?,
    );
    if !path.is_absolute() || !path.is_file() {
        return Err("path must be an existing absolute file path".into());
    }
    Ok(path)
}

fn table_of(plugins: &mut [Box<dyn MemRWPlugin>]) -> Result<&mut TablePluginState, String> {
    plugins
        .iter_mut()
        .find_map(|p| p.as_any_mut()?.downcast_mut::<TablePluginState>())
        .ok_or_else(|| "Table plugin unavailable".into())
}

fn chart_of(plugins: &mut [Box<dyn MemRWPlugin>]) -> Result<&mut ChartPluginState, String> {
    plugins
        .iter_mut()
        .find_map(|p| p.as_any_mut()?.downcast_mut::<ChartPluginState>())
        .ok_or_else(|| "Chart plugin unavailable".into())
}

fn readable_leaves(candidate: &VariableCandidate, out: &mut Vec<VariableCandidate>) {
    if candidate.is_readable() {
        out.push(candidate.clone());
    }
    for child in &candidate.children {
        readable_leaves(child, out);
    }
}

fn pool_id_for(pool: &mut VariablePool, leaf: &VariableCandidate) -> usize {
    pool.find_compatible(&leaf.name, leaf.address, &leaf.ext_type, leaf.size)
        .map(|v| v.id)
        .unwrap_or_else(|| pool.add(&leaf.to_config()))
}

fn pool_id_by_path(pool: &VariablePool, item: &Item) -> Option<usize> {
    item.id.or_else(|| {
        let path = item.path.as_deref()?;
        pool.iter()
            .find(|v| v.name.eq_ignore_ascii_case(path))
            .map(|v| v.id)
    })
}

impl MemRW3App {
    /// Control operations; `None` means "not a control method".
    pub(super) fn ai_control(
        &mut self,
        method: &str,
        args: &Value,
    ) -> Option<Result<Value, String>> {
        if !CONTROL_METHODS.contains(&method) {
            return None;
        }
        if !args.is_object() {
            return Some(Err("arguments must be an object".into()));
        }
        if self.is_flashing() && method != "search_symbols" && method != "list_table" {
            return Some(Err(
                "flashing in progress; try again after it finishes".into()
            ));
        }
        Some(match method {
            "search_symbols" => self.ai_search_symbols(args),
            "list_table" => {
                table_of(&mut self.plugins).map(|t| t.ai_list(&self.session.config.pool))
            }
            "add_variables" => self.ai_add_variables(args),
            "remove_variables" => self.ai_remove_variables(args),
            "set_variables_enabled" => self.ai_set_enabled(args),
            "set_table_refresh" => self.ai_set_table_refresh(args),
            "set_curve" => self.ai_set_curve(args),
            "clear_chart" => self.ai_clear_chart(),
            "set_plugin_paused" => self.ai_set_paused(args),
            "set_acquisition" => self.ai_set_acquisition(args),
            "connect" => self.ai_connect(true),
            "disconnect" => self.ai_connect(false),
            "delete_captures" => self.ai_delete_captures(args),
            "save_captures" => self.ai_save_captures(args),
            "load_config" => input_path(args).and_then(|path| {
                self.load_config_from(&path)?;
                Ok(json!({"loaded": path, "variables": self.session.config.pool.iter().count()}))
            }),
            "save_config" => output_path(args, "json").and_then(|path| {
                self.save_config_to(&path)?;
                Ok(json!({"saved": path}))
            }),
            "load_elf" => self.ai_load_elf(args),
            _ => unreachable!("CONTROL_METHODS and this match stay in sync"),
        })
    }

    fn ai_search_symbols(&self, args: &Value) -> Result<Value, String> {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        if query.len() > 256 {
            return Err("query must be at most 256 bytes".into());
        }
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(50)
            .clamp(1, 200) as usize;
        let depth = args
            .get("max_depth")
            .and_then(Value::as_u64)
            .unwrap_or(4)
            .clamp(0, 8) as usize;
        if !self.variable_tree.has_symbols() {
            return Err("no ELF symbols loaded; load a config or call load_elf first".into());
        }
        Ok(self.variable_tree.ai_search_symbols(query, limit, depth))
    }

    fn ai_add_variables(&mut self, args: &Value) -> Result<Value, String> {
        let items = items(args)?;
        let (to_table, to_chart) = target(args, "to", "table")?;
        let mut results = Vec::new();
        let mut changed = false;
        for item in &items {
            let Some(path) = item.path.as_deref() else {
                results.push(
                    json!({"item": item.describe(), "error": "adding needs a full variable path"}),
                );
                continue;
            };
            let candidate = match self.variable_tree.ai_candidate(path, &item.label) {
                Ok(candidate) => candidate,
                Err(error) => {
                    results.push(json!({"item": path, "error": error}));
                    continue;
                }
            };
            let mut row = json!({"item": path, "resolved": candidate.name, "address": format!("0x{:08X}", candidate.address)});
            if to_table {
                let table = table_of(&mut self.plugins)?;
                match table.ai_add(
                    &candidate,
                    &candidate.label,
                    &item.comment,
                    &mut self.session.config.pool,
                ) {
                    Ok(added) => {
                        row["table"] = added;
                        changed = true;
                    }
                    Err(error) => row["table_error"] = json!(error),
                }
            }
            if to_chart {
                let mut leaves = Vec::new();
                readable_leaves(&candidate, &mut leaves);
                if leaves.len() > MAX_LEAVES_PER_ITEM {
                    row["chart_error"] = json!(format!(
                        "{} has {} fields; add at most {MAX_LEAVES_PER_ITEM} curves per item, pick fields instead",
                        candidate.name,
                        leaves.len()
                    ));
                } else {
                    let pool = &mut self.session.config.pool;
                    let curves: Vec<_> = leaves
                        .iter()
                        .map(|leaf| {
                            let name = if leaves.len() == 1 {
                                candidate.label.clone()
                            } else {
                                leaf.name.clone()
                            };
                            (pool_id_for(pool, leaf), name, item.comment.clone())
                        })
                        .collect();
                    let chart = chart_of(&mut self.plugins)?;
                    match chart.add_chart_variables(&curves, &mut self.session.config.pool) {
                        Ok(_) => {
                            row["chart_curves"] = json!(curves.iter().map(|(id, name, _)| json!({"variable_id": id, "curve_name": name})).collect::<Vec<_>>());
                            changed = true;
                        }
                        Err(error) => row["chart_error"] = json!(error),
                    }
                }
            }
            results.push(row);
        }
        if changed {
            self.rebuild_slots();
        }
        Ok(
            json!({"results": results, "note": "new variables are read once acquisition runs; call list_table / list_chart_curves to confirm"}),
        )
    }

    fn ai_remove_variables(&mut self, args: &Value) -> Result<Value, String> {
        let items = items(args)?;
        let (from_table, from_chart) = target(args, "from", "both")?;
        let mut results = Vec::new();
        let mut actions = Vec::new();
        for item in &items {
            let mut row = json!({"item": item.describe()});
            let mut removed = false;
            if from_table {
                match table_of(&mut self.plugins)?.ai_remove_root(&item.selector()) {
                    Ok((name, mut more)) => {
                        row["table_removed"] = json!(name);
                        actions.append(&mut more);
                        removed = true;
                    }
                    Err(error) => row["table_error"] = json!(error),
                }
            }
            if from_chart {
                match pool_id_by_path(&self.session.config.pool, item) {
                    Some(id) => match chart_of(&mut self.plugins)?.ai_remove_curve(id) {
                        Ok((name, action)) => {
                            row["chart_removed"] = json!(name);
                            actions.push(action);
                            removed = true;
                        }
                        Err(error) => row["chart_error"] = json!(error),
                    },
                    None => row["chart_error"] = json!("not a loaded variable"),
                }
            }
            row["removed"] = json!(removed);
            results.push(row);
        }
        self.handle_plugin_actions(actions);
        Ok(json!({"results": results}))
    }

    fn ai_set_enabled(&mut self, args: &Value) -> Result<Value, String> {
        let items = items(args)?;
        let enabled = flag(args, "enabled")?;
        let selectors: Vec<_> = items.iter().map(Item::selector).collect();
        let (changed, actions) =
            table_of(&mut self.plugins)?.ai_set_enabled(&selectors, enabled)?;
        self.handle_plugin_actions(actions);
        Ok(json!({"enabled": enabled, "changed_leaves": changed,
            "note": "affects Table polling only; remove a Chart curve to stop streaming it"}))
    }

    fn ai_set_table_refresh(&mut self, args: &Value) -> Result<Value, String> {
        let items = items(args)?;
        let hz = args
            .get("refresh_hz")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .ok_or("refresh_hz must be an integer 1..60")?;
        let selectors: Vec<_> = items.iter().map(Item::selector).collect();
        let count = table_of(&mut self.plugins)?.ai_set_refresh(&selectors, hz)?;
        Ok(json!({"refresh_hz": hz, "changed_leaves": count}))
    }

    fn ai_set_curve(&mut self, args: &Value) -> Result<Value, String> {
        let id = args
            .get("variable_id")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .ok_or("variable_id is required")?;
        chart_of(&mut self.plugins)?.ai_set_curve(id, args)
    }

    fn ai_clear_chart(&mut self) -> Result<Value, String> {
        let action = chart_of(&mut self.plugins)?.ai_clear_history();
        self.handle_plugin_actions(vec![action]);
        Ok(
            json!({"cleared": true, "note": "chart history and time base restarted; captures are kept"}),
        )
    }

    fn ai_set_paused(&mut self, args: &Value) -> Result<Value, String> {
        let plugin = match args.get("plugin").and_then(Value::as_str) {
            Some(p @ ("chart" | "table")) => p,
            _ => return Err("plugin must be chart or table".into()),
        };
        let paused = flag(args, "paused")?;
        self.dock.set_plugin_paused(plugin, paused);
        Ok(json!({"plugin": plugin, "paused": paused,
            "note": "a paused panel keeps its data but stops updating; acquisition itself continues"}))
    }

    fn ai_set_acquisition(&mut self, args: &Value) -> Result<Value, String> {
        let running = flag(args, "running")?;
        if running && !self.session.connected {
            return Err(
                "not connected; call connect first and wait for get_status.connected".into(),
            );
        }
        self.set_acquisition_running(running);
        Ok(json!({"running": self.session.is_running(),
            "acquisition_requested": running,
            "target_halted": self.is_target_halted()}))
    }

    fn ai_connect(&mut self, connect: bool) -> Result<Value, String> {
        if self.connection_pending {
            return Ok(json!({"state": "pending", "note": "poll get_status"}));
        }
        if self.session.connected == connect {
            return Ok(json!({"state": if connect { "connected" } else { "disconnected" }}));
        }
        self.sync_connect();
        Ok(
            json!({"state": if connect { "connecting" } else { "disconnecting" },
            "note": "normal attach/detach like the 连接 button (no reset, no halt); poll get_status.connected"}),
        )
    }

    fn ai_delete_captures(&mut self, args: &Value) -> Result<Value, String> {
        let ids = capture_ids(args)?;
        if ids.is_none() && args.get("all").and_then(Value::as_bool) != Some(true) {
            return Err("pass ids or all=true".into());
        }
        let removed = chart_of(&mut self.plugins)?.ai_delete_captures(ids.as_deref());
        Ok(json!({"removed": removed}))
    }

    fn ai_save_captures(&mut self, args: &Value) -> Result<Value, String> {
        let path = output_path(args, "json")?;
        let ids = capture_ids(args)?;
        let (text, count) = chart_of(&mut self.plugins)?.ai_captures_file(ids.as_deref())?;
        std::fs::write(&path, text).map_err(|e| format!("write failed: {e}"))?;
        Ok(json!({"saved": path, "captures": count}))
    }

    fn ai_load_elf(&mut self, args: &Value) -> Result<Value, String> {
        let path = input_path(args)?;
        let text = path.to_str().ok_or("path must be valid UTF-8")?.to_owned();
        self.variable_tree.load_program_path(text)?;
        self.sync_program_to_worker();
        Ok(
            json!({"loaded": path, "note": "existing variables keep their addresses; reload the config to re-trace them"}),
        )
    }
}

fn capture_ids(args: &Value) -> Result<Option<Vec<u64>>, String> {
    match args.get("ids") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(list)) if list.len() <= 64 => list
            .iter()
            .map(|v| {
                v.as_u64()
                    .ok_or_else(|| "ids must be capture ids".to_string())
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err("ids must be an array of at most 64 capture ids".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn items_accept_ids_paths_and_objects_and_reject_bad_input() {
        let parsed = items(&json!({"items": [3, "a.b", {"path": " c ", "label": "x", "comment": "注释"}, {"variable_id": 7}]})).unwrap();
        assert_eq!(parsed.len(), 4);
        assert_eq!(parsed[0].id, Some(3));
        assert_eq!(parsed[1].path.as_deref(), Some("a.b"));
        assert_eq!(parsed[2].path.as_deref(), Some("c"));
        assert_eq!(parsed[2].comment, "注释");
        assert!(matches!(parsed[3].selector(), Selector::Id(7)));
        for bad in [
            json!({}),
            json!({"items": []}),
            json!({"items": [true]}),
            json!({"items": [{"label": "x"}]}),
            json!({"items": [{"path": ""}]}),
            json!({"items": (0..65).collect::<Vec<_>>()}),
        ] {
            assert!(items(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn output_paths_must_be_absolute_json_and_not_overwrite_by_default() {
        let dir = std::env::temp_dir().join(format!("memrw3-ai-control-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("cfg.json");
        assert!(output_path(&json!({"path": "relative.json"}), "json").is_err());
        assert!(output_path(&json!({"path": dir.join("cfg.txt")}), "json").is_err());
        assert!(output_path(&json!({"path": file}), "json").is_ok());
        std::fs::write(&file, "{}").unwrap();
        assert!(output_path(&json!({"path": file}), "json").is_err());
        assert!(output_path(&json!({"path": file, "overwrite": true}), "json").is_ok());
        assert!(input_path(&json!({"path": file})).is_ok());
        assert!(input_path(&json!({"path": dir.join("missing.json")})).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn target_and_capture_id_parsing() {
        assert_eq!(target(&json!({}), "to", "table").unwrap(), (true, false));
        assert_eq!(
            target(&json!({"to": "both"}), "to", "table").unwrap(),
            (true, true)
        );
        assert!(target(&json!({"to": "x"}), "to", "table").is_err());
        assert_eq!(
            capture_ids(&json!({"ids": [1, 2]})).unwrap(),
            Some(vec![1, 2])
        );
        assert!(capture_ids(&json!({"ids": [-1]})).is_err());
        assert_eq!(capture_ids(&json!({})).unwrap(), None);
    }
}
