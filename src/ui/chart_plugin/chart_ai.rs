//! Chart operations for the local AI interface. Mutations mirror the GUI
//! buttons and return the `PluginAction`s the GUI would emit, so pool bindings
//! and acquisition slots stay consistent.

use super::ChartPluginState;
use crate::model::VariableReadClass;
use crate::ui::plugin::PluginAction;
use serde_json::{Value, json};

impl ChartPluginState {
    fn legend_index(&self, variable_id: usize) -> Result<usize, String> {
        self.legends
            .iter()
            .position(|l| l.variable_id == variable_id)
            .ok_or_else(|| {
                format!("variable {variable_id} is not a Chart curve; call list_chart_curves")
            })
    }

    /// Remove a curve as its delete button does; its stream binding is released.
    pub fn ai_remove_curve(
        &mut self,
        variable_id: usize,
    ) -> Result<(String, PluginAction), String> {
        let index = self.legend_index(variable_id)?;
        let name = self.legends[index].curve_name.clone();
        self.remove_legend(index);
        // The GUI emits this from render(); emit it now so it is not delayed or doubled.
        self.removed_var_ids.retain(|id| *id != variable_id);
        Ok((
            name,
            PluginAction::RemoveVariable {
                var_id: variable_id,
                was_enabled: true,
                read_class: VariableReadClass::Stream,
            },
        ))
    }

    /// Curve display settings; omitted fields keep their value.
    /// `buffer_size` 0 keeps the complete history, N keeps the newest N points.
    pub fn ai_set_curve(&mut self, variable_id: usize, args: &Value) -> Result<Value, String> {
        let index = self.legend_index(variable_id)?;
        let visible = match args.get("visible") {
            None => None,
            Some(v) => Some(v.as_bool().ok_or("visible must be a boolean")?),
        };
        let name = match args.get("curve_name") {
            None => None,
            Some(v) => match v.as_str() {
                Some(s) if !s.trim().is_empty() && s.len() <= 256 => Some(s.trim().to_owned()),
                _ => return Err("curve_name must be a non-empty string up to 256 bytes".into()),
            },
        };
        let comment = match args.get("comment") {
            None => None,
            Some(v) => match v.as_str() {
                Some(s) if s.len() <= 1024 => Some(s.to_owned()),
                _ => return Err("comment must be a string up to 1024 bytes".into()),
            },
        };
        let buffer = match args.get("buffer_size") {
            None => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= 100_000_000)
                    .ok_or("buffer_size must be 0..100000000 (0 keeps all)")?,
            ),
        };
        let legend = &mut self.legends[index];
        if let Some(visible) = visible {
            legend.visible = visible;
        }
        if let Some(name) = name {
            legend.curve_name = name;
        }
        if let Some(comment) = comment {
            legend.comment = comment;
        }
        if let Some(buffer) = buffer.filter(|b| *b != legend.buffer_size) {
            legend.buffer_size = buffer;
            legend.prepare_batch(0);
            legend.refresh_plot_bridge();
        }
        Ok(
            json!({"variable_id": variable_id, "curve_name": legend.curve_name, "visible": legend.visible,
            "comment": legend.comment, "buffer_size": legend.buffer_size, "retained_points": legend.data_history.len()}),
        )
    }

    /// Same as the "清空" button: drop all curve history and restart the time base.
    pub fn ai_clear_history(&mut self) -> PluginAction {
        for legend in &mut self.legends {
            legend.data_history.clear();
        }
        self.capture.on_history_reset();
        self.auto_scroll = true;
        self.td_plot_bounds = None;
        self.acq_hz = 0.0;
        self.acq_frame_count = 0;
        PluginAction::ResetTimer
    }

    pub fn ai_delete_captures(&mut self, ids: Option<&[u64]>) -> usize {
        self.capture.ai_delete(ids)
    }

    /// Capture-set JSON (the same format as "保存…") for the selected or all captures.
    pub fn ai_captures_file(&self, ids: Option<&[u64]>) -> Result<(String, usize), String> {
        let selected: Vec<_> = self
            .capture
            .captures
            .iter()
            .filter(|c| ids.is_none_or(|ids| ids.contains(&c.id)))
            .cloned()
            .collect();
        if selected.is_empty() {
            return Err("no captures selected".into());
        }
        Ok((
            super::super::capture::to_file_json(&selected)?,
            selected.len(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwarf::types::{ExtendConfig, ExtendType};
    use crate::model::VariablePool;
    use crate::ui::plugin::MemRWPlugin;

    fn pool_with(n: usize) -> (VariablePool, Vec<usize>) {
        let mut pool = VariablePool::default();
        let ids = (0..n)
            .map(|i| {
                pool.add(&ExtendConfig {
                    name: format!("v{i}"),
                    address: 0x2000_0000 + 4 * i as u64,
                    ext_type: ExtendType::Float,
                    size: 4,
                    array_index: None,
                    array_count: None,
                })
            })
            .collect();
        (pool, ids)
    }

    #[test]
    fn add_set_remove_curves_and_clear_history() {
        let (mut pool, ids) = pool_with(2);
        let mut chart = ChartPluginState::default();
        let items: Vec<_> = ids
            .iter()
            .map(|id| (*id, format!("c{id}"), String::new()))
            .collect();
        assert!(chart.add_chart_variables(&items, &mut pool).unwrap());
        assert_eq!(pool.get(ids[0]).unwrap().stream_readers, 1);
        for i in 0..50 {
            chart.legends[0].push_prepared(i as f64, i as f64);
        }
        let set = chart
            .ai_set_curve(
                ids[0],
                &serde_json::json!({"visible": false, "buffer_size": 10, "curve_name": "速度"}),
            )
            .unwrap();
        assert_eq!(set["retained_points"], 10);
        assert_eq!(set["visible"], false);
        assert!(
            chart
                .ai_set_curve(ids[0], &serde_json::json!({"buffer_size": -1}))
                .is_err()
        );
        assert!(chart.ai_set_curve(99, &serde_json::json!({})).is_err());

        let (name, action) = chart.ai_remove_curve(ids[0]).unwrap();
        assert_eq!(name, "速度");
        assert!(matches!(
            action,
            PluginAction::RemoveVariable {
                read_class: VariableReadClass::Stream,
                ..
            }
        ));
        assert!(chart.removed_var_ids.is_empty());
        assert_eq!(chart.legends.len(), 1);

        chart.legends[0].push_prepared(1.0, 1.0);
        assert!(matches!(chart.ai_clear_history(), PluginAction::ResetTimer));
        assert!(chart.legends[0].data_history.is_empty());
        assert!(chart.ai_captures_file(None).is_err());
        assert_eq!(chart.ai_delete_captures(None), 0);
    }
}
