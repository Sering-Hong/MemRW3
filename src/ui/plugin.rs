use std::collections::HashMap;

use eframe::egui::{self, Ui};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dwarf::types::{ExtendConfig, ExtendType};
use crate::model::{
    DebugCommand, DebugSnapshot, RegisterData, RegisterReadRequest, RegisterWriteRequest,
    VariablePool,
};

pub type FrameData = HashMap<usize, Vec<(f64, [u8; 8])>>;

#[derive(Debug, Clone)]
pub struct VariableCandidate {
    pub label: String,
    pub name: String,
    pub address: u64,
    pub ext_type: ExtendType,
    pub size: u32,
    pub children: Vec<VariableCandidate>,
}

impl VariableCandidate {
    pub fn is_readable(&self) -> bool {
        self.children.is_empty() && self.ext_type != ExtendType::Other
    }

    pub fn to_config(&self) -> ExtendConfig {
        ExtendConfig {
            name: self.name.clone(),
            address: self.address,
            ext_type: self.ext_type.clone(),
            size: self.size,
            array_index: None,
            array_count: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedPluginConfig {
    pub plugin_id: String,
    pub payload: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastLevel {
    Success,
    Error,
}

#[derive(Debug)]
pub enum PluginAction {
    AddToChart {
        variables: Vec<(usize, String, String)>,
    },
    OpenVariableTree {
        plugin_id: String,
        viewport_id: egui::ViewportId,
    },
    LoadProgram {
        path: String,
    },
    RemoveVariable {
        var_id: usize,
        was_enabled: bool,
        read_class: crate::model::VariableReadClass,
    },
    SetVariableEnabled {
        var_id: usize,
        enabled: bool,
        read_class: crate::model::VariableReadClass,
    },
    WriteVariable {
        var_id: usize,
        value: u64,
    },
    ReadRegisters {
        requests: Vec<RegisterReadRequest>,
    },
    WriteRegister {
        request: RegisterWriteRequest,
    },
    ResetTimer,
    RebuildSlots,
    Debug(DebugCommand),
    Toast {
        level: ToastLevel,
        message: String,
    },
}

pub struct PluginRenderContext<'a> {
    pub pool: &'a VariablePool,
    pub running: bool,
    pub viewport_id: egui::ViewportId,
}

pub struct PluginUpdateContext<'a> {
    pub pool: &'a VariablePool,
    pub frame_data: &'a FrameData,
    pub register_data: &'a RegisterData,
    pub running: bool,
    pub acquisition_requested: bool,
    pub connected: bool,
    pub hardware_busy: bool,
    pub debug_snapshot: &'a DebugSnapshot,
    pub egui_ctx: &'a egui::Context,
}

pub trait MemRWPlugin {
    fn id(&self) -> &'static str;
    fn title(&self) -> &'static str;

    fn viewport_size(&self) -> egui::Vec2 {
        egui::vec2(640.0, 400.0)
    }

    fn min_viewport_size(&self) -> egui::Vec2 {
        egui::vec2(320.0, 220.0)
    }

    fn supports_composite_variables(&self) -> bool {
        false
    }

    fn update(&mut self, _ctx: PluginUpdateContext<'_>) -> Vec<PluginAction> {
        Vec::new()
    }

    fn on_enabled_changed(&mut self, _enabled: bool) -> Vec<PluginAction> {
        Vec::new()
    }

    fn reset_data(&mut self) {}

    /// Highest refresh rate requested by this plugin's latest-value readers, Hz.
    /// The acquisition polls table-only variables at the maximum over plugins.
    fn latest_refresh_hz(&self) -> Option<u32> {
        None
    }

    fn render(&mut self, ui: &mut Ui, ctx: PluginRenderContext<'_>) -> Vec<PluginAction>;

    fn add_chart_variables(
        &mut self,
        _variables: &[(usize, String, String)],
        _pool: &mut VariablePool,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn add_variable_ui(
        &mut self,
        ui: &mut Ui,
        node_id: usize,
        default_name: &str,
        candidate: &mut dyn FnMut() -> Result<VariableCandidate, String>,
        pool: &mut VariablePool,
    ) -> Result<bool, String>;

    fn is_dialog_open(&self) -> bool {
        false
    }

    fn sync_annotations(&mut self, _annotations: &[(usize, String, String)]) {}

    fn readonly_annotations(&self) -> Vec<(usize, String, String)> {
        Vec::new()
    }

    fn readonly_history(&self, _variable_id: usize, _query: &HistoryQuery) -> Option<Value> {
        None
    }

    /// Chart curves with retained point counts and recent sample rate (AI interface).
    fn readonly_chart_curves(&self) -> Option<Value> {
        None
    }

    /// Trigger settings and a summary of the triggered captures (AI interface).
    fn readonly_captures(&self) -> Option<Value> {
        None
    }

    /// One triggered capture with its curves and parameter snapshot (AI interface).
    fn readonly_capture(
        &self,
        _capture_id: u64,
        _curves: Option<&[String]>,
    ) -> Option<Result<Value, String>> {
        None
    }

    /// Concrete plugin access for AI control operations (Table/Chart).
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        None
    }

    /// Configure and arm/disarm the host-side trigger. Host UI state only; never touches the target.
    fn ai_set_trigger(&mut self, _args: &Value) -> Option<Result<Value, String>> {
        None
    }

    fn save_config(&self, _pool: &VariablePool) -> Value {
        Value::Null
    }

    fn load_config(&mut self, _payload: &Value, _pool: &mut VariablePool) -> Result<(), String> {
        Ok(())
    }
}

/// Bounded window of retained Chart history requested through the AI interface.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HistoryQuery {
    pub seconds: f64,          // 窗口长度 s，从窗口末端往前
    pub limit: usize,          // 最多返回点数，超出时保留最新的
    pub before_s: Option<f64>, // 只取 time_s 严格小于此值的点，用于向前翻页
    pub columns: bool,         // true 时返回 t/v 两列数组，否则逐点对象
}

pub fn temp_text_value(
    ui: &mut Ui,
    value_id: egui::Id,
    default_id: egui::Id,
    default_name: &str,
) -> String {
    ui.data_mut(|data| {
        let previous_default = data.get_temp::<String>(default_id);
        let mut value = data
            .get_temp::<String>(value_id)
            .unwrap_or_else(|| default_name.to_owned());
        if value.is_empty() || previous_default.as_deref() != Some(default_name) {
            value = default_name.to_owned();
        }
        data.insert_temp(default_id, default_name.to_owned());
        value
    })
}
