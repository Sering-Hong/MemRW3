//! "AI 助手" window: pending request status and result cards.

use crate::ai_assist::{AiCard, AiRequestKind};
use crate::app::MemRW3App;
use crate::model::VariablePool;
use crate::ui::{debug_tools, theme};
use eframe::egui::{self, RichText, Ui};

/// Phrase the user says in the AI session to fetch the pending request.
pub const ASK_PHRASE: &str = "分析 MemRW3 请求";

/// Resolved state of one parameter suggestion against the loaded variables.
struct Resolved {
    var_id: Option<usize>,    // 变量 ID，找不到为 None
    current: String,          // 当前值文本
    raw: Result<u64, String>, // 建议值原始位或错误
}

fn resolve(pool: &VariablePool, name: &str, value: &str) -> Resolved {
    let Some(var) = pool.iter().find(|var| var.name == name) else {
        return Resolved {
            var_id: None,
            current: "—".into(),
            raw: Err("未加载该变量".into()),
        };
    };
    let current = var
        .latest
        .load()
        .map(|(_, raw)| {
            debug_tools::format_number(raw, &var.ext_type, debug_tools::NumberFormat::Decimal)
        })
        .unwrap_or_else(|| "无采样".into());
    Resolved {
        var_id: Some(var.id),
        current,
        raw: crate::ai_write::parse_scalar(value, &var.ext_type),
    }
}

pub fn ai_window(ctx: &egui::Context, app: &mut MemRW3App) {
    if app.ai_assist.card_arrived {
        app.ai_assist.card_arrived = false;
        app.ai_window_open = true;
    }
    if !app.ai_window_open {
        return;
    }
    let mut open = true;
    let mut writes: Vec<(usize, usize, usize, u64)> = Vec::new();
    let mut cancel = false;
    egui::Window::new("AI 助手")
        .open(&mut open)
        .default_width(560.0)
        .resizable(true)
        .collapsible(true)
        .show(ctx, |ui| {
            let colors = theme::palette(ui);
            if !app.ai_interface_ready() {
                ui.label(
                    RichText::new("AI 接口未启动，AI 会话无法取走请求。").color(colors.danger),
                );
            }
            request_status(ui, app, &mut cancel);
            ui.separator();
            if app.ai_assist.cards.is_empty() {
                ui.label(
                    RichText::new("还没有结论。AI 回答后卡片会显示在这里。")
                        .color(colors.text_muted),
                );
            }
            let pool = &app.session.config.pool;
            egui::ScrollArea::vertical()
                .max_height(460.0)
                .show(ui, |ui| {
                    for (card_index, card) in app.ai_assist.cards.iter().enumerate() {
                        egui::CollapsingHeader::new(format!(
                            "{} · {}",
                            card.kind.label(),
                            card.title
                        ))
                        .id_salt(("ai_card", card.request_id))
                        .default_open(card_index == 0)
                        .show(ui, |ui| {
                            card_ui(ui, card, card_index, pool, &mut writes);
                        });
                    }
                });
        });
    app.ai_window_open = open;
    if cancel {
        app.ai_assist.cancel_request();
    }
    for (card_index, suggestion_index, var_id, raw) in writes {
        if app.write_variable_from(var_id, raw, "AI建议") {
            if let Some(suggestion) = app
                .ai_assist
                .cards
                .get_mut(card_index)
                .and_then(|card| card.suggestions.get_mut(suggestion_index))
            {
                suggestion.submitted = true;
            }
        }
    }
}

fn request_status(ui: &mut Ui, app: &MemRW3App, cancel: &mut bool) {
    let colors = theme::palette(ui);
    match &app.ai_assist.request {
        None => {
            ui.label(
                RichText::new(
                    "用法：在图表“测量 A/B”里点“AI 分析”，或在采集状态里点“AI 诊断”；\
                     然后在 Claude 会话里说一句话。",
                )
                .color(colors.text_muted),
            );
        }
        Some(request) => {
            ui.horizontal_wrapped(|ui| {
                ui.strong(format!(
                    "待分析：{} · {}",
                    request.kind.label(),
                    request.title
                ));
                if request.fetched {
                    ui.label(RichText::new("AI 已取走，等待回答…").color(colors.success));
                } else {
                    ui.label(RichText::new("等待 AI 取走").color(colors.warning));
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("在 Claude 会话里说：");
                ui.label(RichText::new(ASK_PHRASE).strong().monospace());
                if ui.button("复制这句话").clicked() {
                    ui.ctx().copy_text(ASK_PHRASE.to_owned());
                }
                if ui.button("取消请求").clicked() {
                    *cancel = true;
                }
            });
        }
    }
}

fn card_ui(
    ui: &mut Ui,
    card: &AiCard,
    card_index: usize,
    pool: &VariablePool,
    writes: &mut Vec<(usize, usize, usize, u64)>,
) {
    let colors = theme::palette(ui);
    ui.label(RichText::new(&card.summary).strong().size(14.0));
    for finding in &card.findings {
        ui.label(format!("• {finding}"));
    }
    if card.suggestions.is_empty() {
        if card.kind == AiRequestKind::Analysis {
            ui.label(RichText::new("没有参数建议").color(colors.text_muted));
        }
        return;
    }
    ui.add_space(4.0);
    ui.label(RichText::new("参数建议（点“写入”才会提交到目标内存）").strong());
    egui::Grid::new(("ai_suggestions", card.request_id))
        .striped(true)
        .num_columns(5)
        .show(ui, |ui| {
            for title in ["变量", "当前值", "建议值", "理由", ""] {
                ui.strong(title);
            }
            ui.end_row();
            for (index, suggestion) in card.suggestions.iter().enumerate() {
                let resolved = resolve(pool, &suggestion.variable, &suggestion.value);
                ui.label(RichText::new(&suggestion.variable).monospace());
                ui.label(&resolved.current);
                ui.label(RichText::new(&suggestion.value).strong());
                ui.add(egui::Label::new(&suggestion.reason).wrap());
                match (&resolved.raw, resolved.var_id) {
                    _ if suggestion.submitted => {
                        ui.label(RichText::new("已提交，见参数修改记录").color(colors.success));
                    }
                    (Ok(raw), Some(var_id)) => {
                        if ui
                            .button(format!("写入 {}", suggestion.value))
                            .on_hover_text(
                                "写入目标 RAM 中的变量，机构可能随之动作。\
                                 写入记录来源为“AI建议”。",
                            )
                            .clicked()
                        {
                            writes.push((card_index, index, var_id, *raw));
                        }
                    }
                    (Err(error), _) => {
                        ui.label(RichText::new(error).color(colors.danger));
                    }
                    (Ok(_), None) => {
                        ui.label(RichText::new("未加载该变量").color(colors.danger));
                    }
                }
                ui.end_row();
            }
        });
}
