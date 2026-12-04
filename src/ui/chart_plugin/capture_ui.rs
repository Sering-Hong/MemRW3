//! Trigger settings row, trigger state machine and the "捕获列表" window.

use super::capture::{
    self, Capture, CaptureCurve, MAX_CAPTURES, ParamValue, TriggerEdge, TriggerWindow,
};
use super::legend::ChartLegend;
use super::step_metrics::{StepMetrics, step_metrics};
use crate::model::VariablePool;
use crate::ui::theme;
use eframe::egui::{self, Color32, RichText, Ui};
use egui_plot::{Legend, Line, Plot, PlotPoints, VLine};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Table variables recorded per capture, at most.
const MAX_PARAMS: usize = 200;
/// Colours cycled for overlaid captures.
const OVERLAY_COLORS: [Color32; 8] = [
    Color32::from_rgb(66, 133, 244),
    Color32::from_rgb(234, 67, 53),
    Color32::from_rgb(52, 168, 83),
    Color32::from_rgb(251, 188, 5),
    Color32::from_rgb(171, 71, 188),
    Color32::from_rgb(0, 172, 193),
    Color32::from_rgb(255, 112, 67),
    Color32::from_rgb(158, 157, 36),
];

/// Trigger that fired and is waiting for its post-trigger samples.
struct Pending {
    t0: f64,                 // 触发时刻，会话时间 s
    unix_ms: u64,            // 触发时主机 Unix 毫秒
    condition: String,       // 触发条件说明
    window: TriggerWindow,   // 触发时的窗口设置
    params: Vec<ParamValue>, // 触发时表格变量值
}

pub struct CaptureState {
    pub bar_open: bool,                  // 显示触发设置行
    pub window_open: bool,               // 显示捕获列表窗口
    pub source: Option<usize>,           // 触发曲线变量 ID
    pub edge: TriggerEdge,               // 触发条件
    pub threshold: f64,                  // 阈值，变量单位
    pub pre_ms: f64,                     // 触发前 ms
    pub post_ms: f64,                    // 触发后 ms
    pub continuous: bool,                // 连续触发
    pub armed: bool,                     // 已布防
    scan_after: f64,                     // 已检查到的会话时间 s
    pending: Option<Pending>,            // 等待后段数据
    pub captures: Vec<Capture>,          // 捕获，按时间先后
    next_id: u64,                        // 下一个捕获序号
    status: String,                      // 触发状态文字
    checked: HashSet<u64>,               // 勾选对比的捕获 ID
    compare_curve: Option<String>,       // 叠加对比的曲线名
    pub metric_feedback: Option<String>, // 指标反馈曲线名
    pub metric_target: Option<String>,   // 指标目标曲线名
    pub metric_band: f64,                // 指标误差带，变量单位
    io_status: String,                   // 打开/保存结果
}

impl Default for CaptureState {
    fn default() -> Self {
        Self {
            bar_open: false,
            window_open: false,
            source: None,
            edge: TriggerEdge::Rising,
            threshold: 0.0,
            pre_ms: 100.0,
            post_ms: 600.0,
            continuous: false,
            armed: false,
            scan_after: f64::NEG_INFINITY,
            pending: None,
            captures: Vec::new(),
            next_id: 1,
            status: String::new(),
            checked: HashSet::new(),
            compare_curve: None,
            metric_feedback: None,
            metric_target: None,
            metric_band: 2.0,
            io_status: String::new(),
        }
    }
}

/// Trigger and metric settings stored in the chart configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedTrigger {
    #[serde(default)]
    pub variable_name: Option<String>, // 触发变量名
    pub edge: TriggerEdge, // 触发条件
    pub threshold: f64,    // 阈值
    pub pre_ms: f64,       // 触发前 ms
    pub post_ms: f64,      // 触发后 ms
    pub continuous: bool,  // 连续触发
    #[serde(default)]
    pub metric_feedback: Option<String>, // 指标反馈曲线名
    #[serde(default)]
    pub metric_target: Option<String>, // 指标目标曲线名
    #[serde(default = "default_band")]
    pub metric_band: f64, // 误差带
}

fn default_band() -> f64 {
    2.0
}

impl CaptureState {
    pub fn save(&self, pool: &VariablePool) -> SavedTrigger {
        SavedTrigger {
            variable_name: self
                .source
                .and_then(|id| pool.get(id))
                .map(|v| v.name.clone()),
            edge: self.edge,
            threshold: self.threshold,
            pre_ms: self.pre_ms,
            post_ms: self.post_ms,
            continuous: self.continuous,
            metric_feedback: self.metric_feedback.clone(),
            metric_target: self.metric_target.clone(),
            metric_band: self.metric_band,
        }
    }

    pub fn load(&mut self, saved: SavedTrigger, legends: &[ChartLegend], pool: &VariablePool) {
        self.source = saved.variable_name.and_then(|name| {
            legends
                .iter()
                .find(|l| pool.get(l.variable_id).is_some_and(|v| v.name == name))
                .map(|l| l.variable_id)
        });
        self.edge = saved.edge;
        self.threshold = if saved.threshold.is_finite() {
            saved.threshold
        } else {
            0.0
        };
        self.pre_ms = clamp_ms(saved.pre_ms, 0.0);
        self.post_ms = clamp_ms(saved.post_ms, 1.0);
        self.continuous = saved.continuous;
        self.metric_feedback = saved.metric_feedback;
        self.metric_target = saved.metric_target;
        self.metric_band = if saved.metric_band.is_finite() && saved.metric_band >= 0.0 {
            saved.metric_band
        } else {
            default_band()
        };
        self.disarm("");
    }

    fn window(&self) -> TriggerWindow {
        TriggerWindow {
            pre_s: self.pre_ms / 1000.0,
            post_s: self.post_ms / 1000.0,
        }
    }

    fn disarm(&mut self, status: &str) {
        self.armed = false;
        self.pending = None;
        self.status = status.to_owned();
    }

    /// Arm on the current history end so old samples never fire.
    pub fn arm(&mut self, legends: &[ChartLegend]) {
        let Some(source) = self.source_legend(legends) else {
            self.status = "先选触发曲线".into();
            return;
        };
        self.scan_after = source
            .data_history
            .back()
            .map_or(f64::NEG_INFINITY, |p| p.x);
        self.pending = None;
        self.armed = true;
        self.status = "等待触发…".into();
    }

    /// Delete captures by id, or all when `ids` is None. Returns how many were removed.
    pub fn ai_delete(&mut self, ids: Option<&[u64]>) -> usize {
        let before = self.captures.len();
        match ids {
            None => self.captures.clear(),
            Some(ids) => self.captures.retain(|c| !ids.contains(&c.id)),
        }
        let kept: HashSet<u64> = self.captures.iter().map(|c| c.id).collect();
        self.checked.retain(|id| kept.contains(id));
        before - self.captures.len()
    }

    pub fn status_text(&self) -> &str {
        &self.status
    }

    /// Trigger settings from the AI interface. Only host-side Chart state changes;
    /// omitted fields keep their current value. `arm` defaults to true.
    pub fn ai_configure(
        &mut self,
        legends: &[ChartLegend],
        args: &serde_json::Value,
    ) -> Result<(), String> {
        let number = |name: &str| -> Result<Option<f64>, String> {
            match args.get(name) {
                None => Ok(None),
                Some(v) => v
                    .as_f64()
                    .filter(|x| x.is_finite())
                    .map(Some)
                    .ok_or_else(|| format!("{name} must be a finite number")),
            }
        };
        let source = match args.get("variable_id") {
            None => self.source,
            Some(v) => {
                let id = v
                    .as_u64()
                    .and_then(|id| usize::try_from(id).ok())
                    .ok_or("variable_id must be a non-negative integer")?;
                if !legends.iter().any(|l| l.variable_id == id) {
                    return Err("variable_id is not a Chart curve; call list_chart_curves".into());
                }
                Some(id)
            }
        };
        let edge = match args.get("edge") {
            None => self.edge,
            Some(v) => serde_json::from_value(v.clone())
                .map_err(|_| "edge must be Rising, Falling, Either, Equals or Change")?,
        };
        let threshold = number("threshold")?.unwrap_or(self.threshold);
        let pre_ms = number("pre_ms")?.map_or(self.pre_ms, |v| clamp_ms(v, 0.0));
        let post_ms = number("post_ms")?.map_or(self.post_ms, |v| clamp_ms(v, 1.0));
        let continuous = match args.get("continuous") {
            None => self.continuous,
            Some(v) => v.as_bool().ok_or("continuous must be a boolean")?,
        };
        let arm = match args.get("arm") {
            None => true,
            Some(v) => v.as_bool().ok_or("arm must be a boolean")?,
        };
        if arm && source.is_none() {
            return Err("variable_id is required before arming".into());
        }
        self.source = source;
        self.edge = edge;
        self.threshold = threshold;
        self.pre_ms = pre_ms;
        self.post_ms = post_ms;
        self.continuous = continuous;
        self.bar_open = true;
        if arm {
            self.arm(legends);
        } else {
            self.disarm("AI 已撤防");
        }
        Ok(())
    }

    pub fn toggle_arm(&mut self, legends: &[ChartLegend]) {
        if self.armed {
            self.disarm("已撤防");
        } else {
            self.arm(legends);
        }
    }

    /// Chart history was cleared and its time base restarted.
    pub fn on_history_reset(&mut self) {
        self.scan_after = f64::NEG_INFINITY;
        if self.pending.take().is_some() {
            self.status = "历史已清空，丢弃未完成的捕获；仍在等待触发".into();
        }
    }

    fn source_legend<'a>(&self, legends: &'a [ChartLegend]) -> Option<&'a ChartLegend> {
        let id = self.source?;
        legends.iter().find(|l| l.variable_id == id)
    }

    /// Run the trigger after new samples arrived. Returns true when a capture
    /// was completed.
    pub fn tick(&mut self, legends: &[ChartLegend], pool: &VariablePool, running: bool) -> bool {
        if !self.armed {
            return false;
        }
        let Some(source) = self.source_legend(legends) else {
            self.disarm("触发曲线已移除，已撤防");
            return false;
        };
        let history = &source.data_history;
        if self.pending.is_none() {
            let from = history.partition_point(|p| p.x <= self.scan_after);
            match capture::find_trigger(history, from, self.edge, self.threshold) {
                Some(t0) => {
                    let window = self.window();
                    self.pending = Some(Pending {
                        t0,
                        unix_ms: crate::ai_readonly::now_ms(),
                        condition: self.edge.describe(&source.curve_name, self.threshold),
                        window,
                        params: snapshot_params(pool),
                    });
                    self.scan_after = t0 + window.post_s;
                    self.status = "已触发，采集后段…".into();
                }
                None => {
                    if let Some(last) = history.back() {
                        self.scan_after = self.scan_after.max(last.x);
                    }
                }
            }
        }
        let Some(pending) = &self.pending else {
            return false;
        };
        let latest = legends
            .iter()
            .filter_map(|l| l.data_history.back().map(|p| p.x))
            .fold(f64::NEG_INFINITY, f64::max);
        // 1 µs tolerance for float rounding of sample times.
        let complete = latest >= pending.t0 + pending.window.post_s - 1e-6;
        if !complete && running {
            return false;
        }
        let pending = self.pending.take().expect("pending checked above");
        let id = self.next_id;
        self.next_id += 1;
        let curves = legends
            .iter()
            .map(|l| CaptureCurve {
                curve: l.curve_name.clone(),
                variable: l.variable_path.clone(),
                comment: l.comment.clone(),
                color: [l.color.r(), l.color.g(), l.color.b(), l.color.a()],
                points: capture::slice_relative(&l.data_history, pending.t0, pending.window),
            })
            .filter(|c| !c.points.is_empty())
            .collect();
        self.captures.push(Capture {
            id,
            unix_ms: pending.unix_ms,
            session_time_s: pending.t0,
            condition: pending.condition,
            pre_s: pending.window.pre_s,
            post_s: pending.window.post_s,
            truncated: !complete,
            note: String::new(),
            curves,
            params: pending.params,
        });
        if self.captures.len() > MAX_CAPTURES {
            let removed = self.captures.remove(0);
            self.checked.remove(&removed.id);
        }
        if self.compare_curve.is_none() {
            self.compare_curve = Some(source.curve_name.clone());
        }
        let truncated = if complete {
            ""
        } else {
            "（采集停止，后段不完整）"
        };
        if self.continuous && running {
            self.status = format!("已捕获 #{id}{truncated}，继续等待触发…");
        } else {
            self.armed = false;
            self.status = format!("已捕获 #{id}{truncated}，已撤防");
        }
        self.window_open = true;
        true
    }
}

fn clamp_ms(value: f64, min: f64) -> f64 {
    if value.is_finite() {
        value.clamp(min, 600_000.0)
    } else {
        min
    }
}

/// Current values of table variables, in decimal text.
fn snapshot_params(pool: &VariablePool) -> Vec<ParamValue> {
    pool.iter()
        .filter(|var| var.latest_readers > 0)
        .filter_map(|var| {
            let (_, raw) = var.latest.load()?;
            Some(ParamValue {
                variable: var.name.clone(),
                value: crate::ui::debug_tools::format_number(
                    raw,
                    &var.ext_type,
                    crate::ui::debug_tools::NumberFormat::Decimal,
                ),
            })
        })
        .take(MAX_PARAMS)
        .collect()
}

/// Settings row shown under the chart toolbar while "触发捕获" is open.
pub fn trigger_bar(ui: &mut Ui, state: &mut CaptureState, legends: &[ChartLegend]) {
    let colors = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.strong("触发");
        ui.add_enabled_ui(!state.armed, |ui| {
            let text = state
                .source_legend(legends)
                .map(|l| l.curve_name.clone())
                .unwrap_or_else(|| "选曲线".into());
            egui::ComboBox::from_id_salt("trigger_source")
                .selected_text(text)
                .show_ui(ui, |ui| {
                    for legend in legends {
                        ui.selectable_value(
                            &mut state.source,
                            Some(legend.variable_id),
                            &legend.curve_name,
                        );
                    }
                });
            egui::ComboBox::from_id_salt("trigger_edge")
                .selected_text(state.edge.label())
                .show_ui(ui, |ui| {
                    for edge in TriggerEdge::ALL {
                        ui.selectable_value(&mut state.edge, edge, edge.label());
                    }
                });
            if state.edge.uses_threshold() {
                ui.add(egui::DragValue::new(&mut state.threshold).speed(0.1));
            }
            ui.label("前");
            ui.add(
                egui::DragValue::new(&mut state.pre_ms)
                    .range(0.0..=600_000.0)
                    .suffix(" ms"),
            );
            ui.label("后");
            ui.add(
                egui::DragValue::new(&mut state.post_ms)
                    .range(1.0..=600_000.0)
                    .suffix(" ms"),
            );
            ui.checkbox(&mut state.continuous, "连续")
                .on_hover_text("触发一次后继续等待下一次；不勾选则捕获一次后自动撤防");
        });
        let arm_text = if state.armed {
            "撤防 (T)"
        } else {
            "布防 (T)"
        };
        let arm = egui::Button::selectable(state.armed, RichText::new(arm_text).strong())
            .min_size(egui::vec2(0.0, 22.0));
        if ui
            .add_enabled(state.source.is_some(), arm)
            .on_hover_text("布防后只看之后的新样本。鼠标在图表上时按 T 布防/撤防。")
            .on_disabled_hover_text("先选触发曲线")
            .clicked()
        {
            state.toggle_arm(legends);
        }
        if !state.status.is_empty() {
            let color = if state.armed {
                colors.warning
            } else {
                colors.text_muted
            };
            ui.label(RichText::new(&state.status).color(color));
        }
    });
    ui.label(
        RichText::new("触发在主机对已采样数据判断，时刻精度等于采样周期。")
            .size(11.0)
            .color(colors.text_muted),
    );
}

/// Step metrics of one capture, with t = 0 as the step instant.
fn capture_metrics(
    c: &Capture,
    feedback: &str,
    target: Option<&str>,
    band: f64,
) -> Option<StepMetrics> {
    let to_pairs = |curve: &CaptureCurve| -> Vec<(f64, f64)> {
        curve.points.iter().map(|p| (p[0], p[1])).collect()
    };
    let fb = to_pairs(c.curve(feedback)?);
    let tg = target.and_then(|name| c.curve(name)).map(to_pairs);
    let end = fb.last().map_or(c.post_s, |p| p.0);
    step_metrics(&fb, tg.as_deref(), 0.0, end, band)
}

fn curve_names(captures: &[Capture]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for c in captures {
        for curve in &c.curves {
            if !names.contains(&curve.curve) {
                names.push(curve.curve.clone());
            }
        }
    }
    names
}

fn name_combo(ui: &mut Ui, id: &str, names: &[String], value: &mut Option<String>, none: &str) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(value.clone().unwrap_or_else(|| none.to_owned()))
        .show_ui(ui, |ui| {
            ui.selectable_value(value, None, none);
            for name in names {
                ui.selectable_value(value, Some(name.clone()), name);
            }
        });
}

fn ms(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |t| format!("{:.1}", t * 1000.0))
}

fn num(value: f64) -> String {
    if value == 0.0 || (value.abs() >= 0.01 && value.abs() < 1e6) {
        format!("{value:.3}")
    } else {
        format!("{value:.3e}")
    }
}

/// The "捕获列表" window: list, metrics, parameter diffs and overlay plot.
pub fn capture_window(ctx: &egui::Context, id: egui::Id, state: &mut CaptureState) {
    if !state.window_open {
        return;
    }
    let mut open = true;
    egui::Window::new(format!("捕获列表（{}）", state.captures.len()))
        .id(id)
        .open(&mut open)
        .default_width(820.0)
        .default_height(560.0)
        .resizable(true)
        .collapsible(true)
        .show(ctx, |ui| window_body(ui, state));
    state.window_open = open;
}

fn window_body(ui: &mut Ui, state: &mut CaptureState) {
    let colors = theme::palette(ui);
    file_buttons(ui, state);
    if state.captures.is_empty() {
        ui.label(
            RichText::new("还没有捕获。在图表上点“触发捕获 (T)”，选曲线和条件后布防；或打开已保存的捕获文件。")
                .color(colors.text_muted),
        );
        return;
    }
    let names = curve_names(&state.captures);
    ui.horizontal_wrapped(|ui| {
        ui.strong("指标");
        ui.label("反馈");
        name_combo(
            ui,
            "cap_metric_fb",
            &names,
            &mut state.metric_feedback,
            "选择",
        );
        ui.label("目标");
        name_combo(
            ui,
            "cap_metric_target",
            &names,
            &mut state.metric_target,
            "无（用尾段均值）",
        );
        ui.label("误差带 ±");
        ui.add(
            egui::DragValue::new(&mut state.metric_band)
                .speed(0.1)
                .range(0.0..=f64::MAX),
        );
        ui.label(
            RichText::new("以触发时刻为阶跃起点")
                .size(11.0)
                .color(colors.text_muted),
        );
    });
    list_grid(ui, state, colors);
    ui.separator();
    overlay_plot(ui, state, &names);
}

fn file_buttons(ui: &mut Ui, state: &mut CaptureState) {
    ui.horizontal_wrapped(|ui| {
        if ui
            .button("打开…")
            .on_hover_text("追加载入已保存的捕获文件")
            .clicked()
        {
            open_file(state);
        }
        let any = !state.captures.is_empty();
        let scope = if state.checked.is_empty() {
            "全部"
        } else {
            "所选"
        };
        if ui
            .add_enabled(any, egui::Button::new(format!("保存{scope}…")))
            .clicked()
        {
            save_file(state);
        }
        if ui
            .add_enabled(any, egui::Button::new(format!("导出{scope} CSV…")))
            .clicked()
        {
            export_csv(state);
        }
        if ui.add_enabled(any, egui::Button::new("清空列表")).clicked() {
            state.captures.clear();
            state.checked.clear();
            state.io_status = "列表已清空（未保存的捕获已丢弃）".into();
        }
        if !state.io_status.is_empty() {
            ui.label(&state.io_status);
        }
    });
}

fn scoped(state: &CaptureState) -> Vec<Capture> {
    state
        .captures
        .iter()
        .filter(|c| state.checked.is_empty() || state.checked.contains(&c.id))
        .cloned()
        .collect()
}

fn open_file(state: &mut CaptureState) {
    let Some(path) = crate::ui::file_dialog()
        .add_filter("MemRW3 捕获", &["mrcap", "json"])
        .pick_file()
    else {
        return;
    };
    let result = std::fs::read_to_string(&path)
        .map_err(|e| e.to_string())
        .and_then(|text| capture::from_file_json(&text));
    match result {
        Ok(loaded) => {
            let count = loaded.len();
            for mut c in loaded {
                c.id = state.next_id;
                state.next_id += 1;
                state.captures.push(c);
            }
            if state.captures.len() > MAX_CAPTURES {
                let excess = state.captures.len() - MAX_CAPTURES;
                state.captures.drain(..excess);
            }
            if state.compare_curve.is_none() {
                state.compare_curve = curve_names(&state.captures).into_iter().next();
            }
            state.io_status = format!("已载入 {count} 条捕获（重新编号）");
        }
        Err(e) => state.io_status = format!("打开失败：{e}"),
    }
}

fn save_file(state: &mut CaptureState) {
    let Some(path) = crate::ui::file_dialog()
        .add_filter("MemRW3 捕获", &["mrcap"])
        .set_file_name("捕获.mrcap")
        .save_file()
    else {
        return;
    };
    let captures = scoped(state);
    state.io_status = match capture::to_file_json(&captures)
        .and_then(|text| std::fs::write(&path, text).map_err(|e| e.to_string()))
    {
        Ok(()) => format!("已保存 {} 条捕获", captures.len()),
        Err(e) => format!("保存失败：{e}"),
    };
}

fn export_csv(state: &mut CaptureState) {
    let Some(path) = crate::ui::file_dialog()
        .add_filter("CSV", &["csv"])
        .set_file_name("捕获.csv")
        .save_file()
    else {
        return;
    };
    let captures = scoped(state);
    state.io_status = match std::fs::File::create(&path).and_then(|file| {
        let mut writer = std::io::BufWriter::new(file);
        let rows = capture::write_csv(&mut writer, &captures)?;
        std::io::Write::flush(&mut writer)?;
        Ok(rows)
    }) {
        Ok(rows) => format!("已导出 {rows} 行"),
        Err(e) => format!("导出失败：{e}"),
    };
}

fn list_grid(ui: &mut Ui, state: &mut CaptureState, colors: theme::Palette) {
    let feedback = state.metric_feedback.clone();
    let target = state.metric_target.clone();
    let band = state.metric_band;
    let mut remove: Option<u64> = None;
    egui::ScrollArea::vertical()
        .id_salt("capture_list")
        .max_height(220.0)
        .show(ui, |ui| {
            egui::Grid::new("capture_grid")
                .striped(true)
                .spacing([10.0, 4.0])
                .show(ui, |ui| {
                    for title in [
                        "对比",
                        "#",
                        "备注",
                        "触发",
                        "上升ms",
                        "超调",
                        "调节ms",
                        "稳态误差",
                        "参数变化（对上一条）",
                        "",
                    ] {
                        ui.strong(title);
                    }
                    ui.end_row();
                    for index in 0..state.captures.len() {
                        let id = state.captures[index].id;
                        let mut checked = state.checked.contains(&id);
                        if ui.checkbox(&mut checked, "").changed() {
                            if checked {
                                state.checked.insert(id);
                            } else {
                                state.checked.remove(&id);
                            }
                        }
                        let c = &state.captures[index];
                        let mut label = RichText::new(format!("#{id}"));
                        if c.truncated {
                            label = label.color(colors.warning);
                        }
                        ui.label(label).on_hover_text(format!(
                            "会话时间 {:.3} s · 前 {:.0} ms / 后 {:.0} ms{}",
                            c.session_time_s,
                            c.pre_s * 1000.0,
                            c.post_s * 1000.0,
                            if c.truncated {
                                " · 后段不完整"
                            } else {
                                ""
                            }
                        ));
                        let note = &mut state.captures[index].note;
                        ui.add(
                            egui::TextEdit::singleline(note)
                                .desired_width(110.0)
                                .hint_text("如 kp=25"),
                        );
                        let c = &state.captures[index];
                        ui.label(&c.condition);
                        let metrics = feedback
                            .as_deref()
                            .and_then(|fb| capture_metrics(c, fb, target.as_deref(), band));
                        match metrics {
                            Some(m) => {
                                ui.label(ms(m.rise_time));
                                ui.label(format!("{} ({:.1}%)", num(m.overshoot), m.overshoot_pct));
                                match m.settling_time {
                                    Some(t) => ui.label(format!("{:.1}", t * 1000.0)),
                                    None => ui.label(RichText::new("未稳定").color(colors.warning)),
                                };
                                ui.label(num(m.steady_error));
                            }
                            None => {
                                for _ in 0..4 {
                                    ui.label("—");
                                }
                            }
                        }
                        if index == 0 {
                            ui.label(RichText::new("—").color(colors.text_muted));
                        } else {
                            let diff = capture::param_diff(&state.captures[index - 1], c);
                            let text = capture::diff_text(&diff);
                            let short: String = text.chars().take(48).collect();
                            let shown = if short.len() < text.len() {
                                format!("{short}…")
                            } else {
                                short
                            };
                            let color = if diff.is_empty() {
                                colors.text_muted
                            } else {
                                colors.accent_hover
                            };
                            ui.label(RichText::new(shown).color(color)).on_hover_text(
                                if diff.is_empty() {
                                    "表格变量与上一条相同".to_owned()
                                } else {
                                    diff.iter()
                                        .map(|(n, o, v)| format!("{n}: {o} → {v}"))
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                },
                            );
                        }
                        if ui.small_button("删除").clicked() {
                            remove = Some(id);
                        }
                        ui.end_row();
                    }
                });
        });
    if let Some(id) = remove {
        state.captures.retain(|c| c.id != id);
        state.checked.remove(&id);
    }
    if feedback.is_none() {
        ui.label(
            RichText::new("选“反馈”曲线后显示阶跃指标；参数变化来自触发时表格中的变量。")
                .size(11.0)
                .color(colors.text_muted),
        );
    }
}

fn overlay_plot(ui: &mut Ui, state: &mut CaptureState, names: &[String]) {
    let colors = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.strong("叠加对比");
        egui::ComboBox::from_id_salt("cap_compare_curve")
            .selected_text(
                state
                    .compare_curve
                    .clone()
                    .unwrap_or_else(|| "选曲线".into()),
            )
            .show_ui(ui, |ui| {
                for name in names {
                    ui.selectable_value(&mut state.compare_curve, Some(name.clone()), name);
                }
            });
        let hint = if state.checked.is_empty() {
            "未勾选时显示最近 3 条；勾选“对比”可指定"
        } else {
            "显示勾选的捕获，t=0 为触发时刻"
        };
        ui.label(RichText::new(hint).size(11.0).color(colors.text_muted));
    });
    let Some(curve) = state.compare_curve.clone() else {
        return;
    };
    let shown: Vec<&Capture> = if state.checked.is_empty() {
        let n = state.captures.len();
        state.captures[n.saturating_sub(3)..].iter().collect()
    } else {
        state
            .captures
            .iter()
            .filter(|c| state.checked.contains(&c.id))
            .collect()
    };
    Plot::new("capture_overlay")
        .legend(Legend::default())
        .x_axis_label("相对触发 ms")
        .height(ui.available_height().max(180.0))
        .show(ui, |plot| {
            plot.vline(VLine::new("触发", 0.0).color(colors.text_muted));
            for (k, c) in shown.iter().enumerate() {
                let Some(points) = c.curve(&curve) else {
                    continue;
                };
                let name = if c.note.is_empty() {
                    format!("#{}", c.id)
                } else {
                    format!("#{} {}", c.id, c.note)
                };
                let line: PlotPoints = points
                    .points
                    .iter()
                    .map(|p| [p[0] * 1000.0, p[1]])
                    .collect();
                plot.line(Line::new(name, line).color(OVERLAY_COLORS[k % OVERLAY_COLORS.len()]));
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwarf::types::{ExtendConfig, ExtendType};

    fn setup() -> (VariablePool, Vec<ChartLegend>) {
        let mut pool = VariablePool::default();
        let id = pool.add(&ExtendConfig {
            name: "g.target".into(),
            address: 0x2000_0000,
            ext_type: ExtendType::Float,
            size: 4,
            array_index: None,
            array_count: None,
        });
        let legend = ChartLegend::new(id, "target".into());
        (pool, vec![legend])
    }

    fn push(legends: &mut [ChartLegend], t: f64, y: f64) {
        legends[0].push_prepared(t, y);
    }

    #[test]
    fn ai_configure_arms_validates_and_feeds_captures_view() {
        let (pool, mut legends) = setup();
        let id = legends[0].variable_id;
        let mut state = CaptureState::default();
        assert!(
            state
                .ai_configure(&legends, &serde_json::json!({"edge":"Rising"}))
                .is_err()
        );
        assert!(
            state
                .ai_configure(&legends, &serde_json::json!({"variable_id":id+99}))
                .is_err()
        );
        assert!(
            state
                .ai_configure(
                    &legends,
                    &serde_json::json!({"variable_id":id,"edge":"Bogus"})
                )
                .is_err()
        );
        assert!(
            state
                .ai_configure(
                    &legends,
                    &serde_json::json!({"variable_id":id,"pre_ms":"x"})
                )
                .is_err()
        );
        assert!(!state.armed && state.source.is_none());
        for i in 0..10 {
            push(&mut legends, i as f64 * 0.01, 0.0);
        }
        state
            .ai_configure(&legends, &serde_json::json!({"variable_id":id,"edge":"Equals","threshold":5.0,"pre_ms":20.0,"post_ms":1e9}))
            .unwrap();
        assert!(state.armed && state.bar_open);
        assert_eq!(state.post_ms, 600_000.0);
        state
            .ai_configure(&legends, &serde_json::json!({"post_ms":30.0}))
            .unwrap();
        assert_eq!(state.edge, TriggerEdge::Equals);
        push(&mut legends, 0.10, 5.0);
        for i in 11..=14 {
            push(&mut legends, i as f64 * 0.01, 5.0);
        }
        assert!(state.tick(&legends, &pool, true));
        let view = super::super::ai_view::captures(&state, &legends);
        assert_eq!(view["captures"].as_array().unwrap().len(), 1);
        assert_eq!(view["trigger"]["armed"], false);
        let full =
            super::super::ai_view::capture(&state, 1, Some(&["target".to_string()])).unwrap();
        assert_eq!(
            full["curves"][0]["t"].as_array().unwrap().len(),
            full["curves"][0]["v"].as_array().unwrap().len()
        );
        assert!(super::super::ai_view::capture(&state, 1, Some(&["none".to_string()])).unwrap()["curves"].as_array().unwrap().is_empty());
        assert!(super::super::ai_view::capture(&state, 9, None).is_err());
        state
            .ai_configure(&legends, &serde_json::json!({"arm":false}))
            .unwrap();
        assert!(!state.armed);
    }

    #[test]
    fn single_capture_waits_for_post_window_then_disarms() {
        let (pool, mut legends) = setup();
        let mut state = CaptureState {
            source: Some(legends[0].variable_id),
            threshold: 5.0,
            pre_ms: 20.0,
            post_ms: 50.0,
            ..Default::default()
        };
        for i in 0..10 {
            push(&mut legends, i as f64 * 0.01, 0.0);
        }
        state.arm(&legends);
        assert!(!state.tick(&legends, &pool, true));
        push(&mut legends, 0.10, 10.0);
        assert!(!state.tick(&legends, &pool, true));
        assert!(state.pending.is_some());
        for i in 11..=15 {
            push(&mut legends, i as f64 * 0.01, 10.0);
        }
        assert!(state.tick(&legends, &pool, true));
        assert!(!state.armed);
        let c = &state.captures[0];
        assert!(!c.truncated);
        let times: Vec<i64> = c.curves[0]
            .points
            .iter()
            .map(|p| (p[0] * 1000.0).round() as i64)
            .collect();
        assert_eq!(times, vec![-20, -10, 0, 10, 20, 30, 40, 50]);
    }

    #[test]
    fn arming_ignores_old_crossings_and_continuous_rearms() {
        let (pool, mut legends) = setup();
        push(&mut legends, 0.0, 0.0);
        push(&mut legends, 0.01, 10.0);
        let mut state = CaptureState {
            source: Some(legends[0].variable_id),
            threshold: 5.0,
            pre_ms: 0.0,
            post_ms: 10.0,
            continuous: true,
            ..Default::default()
        };
        state.arm(&legends);
        push(&mut legends, 0.02, 10.0);
        assert!(!state.tick(&legends, &pool, true));
        assert!(state.pending.is_none());
        push(&mut legends, 0.03, 0.0);
        push(&mut legends, 0.04, 10.0);
        push(&mut legends, 0.05, 10.0);
        assert!(state.tick(&legends, &pool, true));
        assert!(state.armed);
        push(&mut legends, 0.06, 0.0);
        push(&mut legends, 0.07, 10.0);
        push(&mut legends, 0.08, 10.0);
        assert!(state.tick(&legends, &pool, true));
        assert_eq!(state.captures.len(), 2);
        assert!((state.captures[1].session_time_s - 0.07).abs() < 1e-9);
    }

    #[test]
    fn stopping_acquisition_finishes_a_truncated_capture() {
        let (pool, mut legends) = setup();
        push(&mut legends, 0.0, 0.0);
        let mut state = CaptureState {
            source: Some(legends[0].variable_id),
            threshold: 5.0,
            post_ms: 500.0,
            continuous: true,
            ..Default::default()
        };
        state.arm(&legends);
        push(&mut legends, 0.01, 10.0);
        assert!(!state.tick(&legends, &pool, true));
        assert!(state.tick(&legends, &pool, false));
        assert!(state.captures[0].truncated);
        assert!(!state.armed);
    }

    #[test]
    fn metrics_use_the_trigger_as_step_instant() {
        // Feedback starts moving 20 ms after the trigger and settles by 60 ms.
        let points: Vec<[f64; 2]> = (0..=50)
            .map(|i| {
                let t = i as f64 * 0.01 - 0.1;
                let y = ((t - 0.02) / 0.04).clamp(0.0, 1.0) * 10.0;
                [t, y]
            })
            .collect();
        let c = Capture {
            id: 1,
            unix_ms: 0,
            session_time_s: 0.0,
            condition: String::new(),
            pre_s: 0.1,
            post_s: 0.4,
            truncated: false,
            note: String::new(),
            curves: vec![CaptureCurve {
                curve: "fb".into(),
                variable: "g.fb".into(),
                comment: String::new(),
                color: [0; 4],
                points,
            }],
            params: Vec::new(),
        };
        assert!(capture_metrics(&c, "missing", None, 1.0).is_none());
        let m = capture_metrics(&c, "fb", None, 0.5).expect("step after trigger");
        assert_eq!(m.initial, 0.0);
        assert!((m.final_value - 10.0).abs() < 1e-9);
        let settle = m.settling_time.expect("settles");
        assert!(settle > 0.05 && settle < 0.07, "settling {settle}");
    }
}
