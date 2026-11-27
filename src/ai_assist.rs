//! AI assistance through the existing MCP channel.
//!
//! The UI packs an analysis request; an external AI session (e.g. Claude via
//! the `memrw3` MCP server) fetches it with `get_ai_request` and answers with
//! `post_ai_card`. Cards are only displayed: parameter suggestions are written
//! solely when the user clicks the write button, through the manual write path.

use serde_json::{Value, json};

/// Maximum cards kept for display.
const MAX_CARDS: usize = 5;
/// Bounds that keep a malformed card from flooding the UI.
const MAX_SUMMARY_CHARS: usize = 600;
const MAX_FINDINGS: usize = 12;
const MAX_FINDING_CHARS: usize = 600;
const MAX_SUGGESTIONS: usize = 8;
const MAX_REASON_CHARS: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiRequestKind {
    Analysis,  // 测量区间分析
    Diagnosis, // 采集性能诊断
}

impl AiRequestKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Analysis => "区间分析",
            Self::Diagnosis => "采集诊断",
        }
    }

    fn key(self) -> &'static str {
        match self {
            Self::Analysis => "analysis",
            Self::Diagnosis => "diagnosis",
        }
    }
}

#[derive(Debug, Clone)]
pub struct AiRequest {
    pub id: u64,             // 请求编号，卡片需回传
    pub kind: AiRequestKind, // 请求类型
    pub title: String,       // 界面显示标题
    pub created_ms: u64,     // 创建时间 Unix ms
    pub fetched: bool,       // AI 是否已取走
    pub payload: Value,      // 发给 AI 的数据包
}

#[derive(Debug, Clone, PartialEq)]
pub struct AiSuggestion {
    pub variable: String, // 完整变量名
    pub value: String,    // 建议值，十进制文本
    pub reason: String,   // 理由
    pub submitted: bool,  // 用户是否已点写入
}

#[derive(Debug, Clone, PartialEq)]
pub struct AiCard {
    pub request_id: u64,                // 对应请求编号
    pub kind: AiRequestKind,            // 请求类型
    pub title: String,                  // 请求标题
    pub summary: String,                // 一句话结论
    pub findings: Vec<String>,          // 现象/原因/依据
    pub suggestions: Vec<AiSuggestion>, // 参数改动草案
    pub received_ms: u64,               // 收到时间 Unix ms
}

#[derive(Default)]
pub struct AiAssist {
    pub request: Option<AiRequest>,
    pub cards: Vec<AiCard>,
    next_id: u64,
    /// Set when a new card arrives so the UI can bring its window forward.
    pub card_arrived: bool,
}

impl AiAssist {
    /// Queue a request; a newer request replaces an unanswered one.
    pub fn post_request(&mut self, kind: AiRequestKind, title: String, payload: Value) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.request = Some(AiRequest {
            id,
            kind,
            title,
            created_ms: crate::ai_readonly::now_ms(),
            fetched: false,
            payload,
        });
        id
    }

    pub fn cancel_request(&mut self) {
        self.request = None;
    }

    /// MCP `get_ai_request`.
    pub fn take_for_ai(&mut self) -> Value {
        match &mut self.request {
            Some(request) => {
                request.fetched = true;
                json!({
                    "pending": true,
                    "request_id": request.id,
                    "kind": request.kind.key(),
                    "title": request.title,
                    "created_at_ms": request.created_ms,
                    "payload": request.payload,
                    "answer_with": "post_ai_card",
                    "instructions": ANSWER_INSTRUCTIONS,
                })
            }
            None => json!({
                "pending": false,
                "note": "没有待处理的请求。请让用户在 MemRW3 中点“AI 分析”或采集状态里的“AI 诊断”。"
            }),
        }
    }

    /// MCP `post_ai_card`.
    pub fn accept_card(&mut self, args: &Value) -> Result<Value, String> {
        let request = self
            .request
            .as_ref()
            .ok_or("没有待回答的请求；可能已被用户取消或替换，请重新 get_ai_request")?;
        let card = parse_card(args, request)?;
        let suggestions = card.suggestions.len();
        self.request = None;
        self.cards.insert(0, card);
        self.cards.truncate(MAX_CARDS);
        self.card_arrived = true;
        Ok(json!({
            "shown": true,
            "suggestions": suggestions,
            "note": "卡片已显示；参数建议只有用户点击写入后才会提交。"
        }))
    }
}

const ANSWER_INSTRUCTIONS: &str = "分析 payload 后调用 post_ai_card 回传：summary 一句话结论；\
findings 列出现象、可能原因和依据的具体数值；suggestions 仅在有把握时给出，variable 必须是 payload 中 parameters 列出的变量名，\
value 为十进制文本，reason 说明预期效果与风险。不要调用 write_variable 代替用户写入。诊断类请求 suggestions 留空。";

fn bounded_text(value: Option<&Value>, field: &str, max: usize) -> Result<String, String> {
    let text = value
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{field} 必须是字符串"))?
        .trim();
    if text.is_empty() {
        return Err(format!("{field} 不能为空"));
    }
    Ok(truncate_chars(text, max))
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut cut: String = text.chars().take(max).collect();
        cut.push('…');
        cut
    }
}

/// Validate a card posted by the AI against the pending request.
pub fn parse_card(args: &Value, request: &AiRequest) -> Result<AiCard, String> {
    if !args.is_object() {
        return Err("arguments must be an object".into());
    }
    let request_id = args
        .get("request_id")
        .and_then(Value::as_u64)
        .ok_or("request_id 必须是整数")?;
    if request_id != request.id {
        return Err(format!(
            "request_id {request_id} 不是当前请求（{}）；请重新 get_ai_request",
            request.id
        ));
    }
    let summary = bounded_text(args.get("summary"), "summary", MAX_SUMMARY_CHARS)?;
    let findings = match args.get("findings") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .take(MAX_FINDINGS)
            .map(|item| bounded_text(Some(item), "findings[]", MAX_FINDING_CHARS))
            .collect::<Result<_, _>>()?,
        Some(_) => return Err("findings 必须是字符串数组".into()),
    };
    let suggestions = match args.get("suggestions") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => {
            if items.len() > MAX_SUGGESTIONS {
                return Err(format!("suggestions 最多 {MAX_SUGGESTIONS} 条"));
            }
            items
                .iter()
                .map(|item| {
                    Ok(AiSuggestion {
                        variable: bounded_text(item.get("variable"), "variable", 256)?,
                        value: bounded_text(item.get("value"), "value", 64)?,
                        reason: bounded_text(item.get("reason"), "reason", MAX_REASON_CHARS)?,
                        submitted: false,
                    })
                })
                .collect::<Result<_, String>>()?
        }
        Some(_) => return Err("suggestions 必须是数组".into()),
    };
    if request.kind == AiRequestKind::Diagnosis && !suggestions.is_empty() {
        return Err("诊断类请求不接受参数写入建议，请把建议写进 findings".into());
    }
    Ok(AiCard {
        request_id,
        kind: request.kind,
        title: request.title.clone(),
        summary,
        findings,
        suggestions,
        received_ms: crate::ai_readonly::now_ms(),
    })
}

/// Evenly downsample `points` to at most `max` samples, keeping both ends.
pub fn downsample(points: &[(f64, f64)], max: usize) -> Vec<(f64, f64)> {
    if points.len() <= max || max < 2 {
        return points.to_vec();
    }
    let step = (points.len() - 1) as f64 / (max - 1) as f64;
    (0..max)
        .map(|i| points[((i as f64 * step).round() as usize).min(points.len() - 1)])
        .collect()
}

/// Round to `digits` significant digits so payloads stay compact.
pub fn round_sig(value: f64, digits: i32) -> f64 {
    if value == 0.0 || !value.is_finite() {
        return value;
    }
    let scale = 10f64.powi(digits - 1 - value.abs().log10().floor() as i32);
    (value * scale).round() / scale
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assist_with(kind: AiRequestKind) -> (AiAssist, u64) {
        let mut assist = AiAssist::default();
        let id = assist.post_request(kind, "测试".into(), json!({"x":1}));
        (assist, id)
    }

    #[test]
    fn request_is_fetched_and_answered_once() {
        let (mut assist, id) = assist_with(AiRequestKind::Analysis);
        let fetched = assist.take_for_ai();
        assert_eq!(fetched["pending"], true);
        assert_eq!(fetched["request_id"], id);
        assert!(assist.request.as_ref().unwrap().fetched);
        let reply = assist
            .accept_card(&json!({
                "request_id": id,
                "summary": "超调偏大",
                "findings": ["超调 3 mm"],
                "suggestions": [{"variable":"g_tune.kp","value":"20","reason":"降低超调"}]
            }))
            .unwrap();
        assert_eq!(reply["suggestions"], 1);
        assert!(assist.request.is_none());
        assert!(assist.card_arrived);
        assert_eq!(assist.cards[0].suggestions[0].variable, "g_tune.kp");
        assert_eq!(assist.take_for_ai()["pending"], false);
        assert!(
            assist
                .accept_card(&json!({"request_id": id, "summary": "x"}))
                .is_err()
        );
    }

    #[test]
    fn stale_or_malformed_cards_are_rejected() {
        let (mut assist, id) = assist_with(AiRequestKind::Analysis);
        assert!(
            assist
                .accept_card(&json!({"request_id": id + 1, "summary": "x"}))
                .is_err()
        );
        assert!(
            assist
                .accept_card(&json!({"request_id": id, "summary": ""}))
                .is_err()
        );
        assert!(
            assist
                .accept_card(&json!({"request_id": id, "summary": "x", "findings": "no"}))
                .is_err()
        );
        assert!(
            assist
                .accept_card(&json!({"request_id": id, "summary": "x",
                    "suggestions": [{"variable":"a","value":"1"}]}))
                .is_err()
        );
        assert!(assist.request.is_some(), "failed posts keep the request");
    }

    #[test]
    fn diagnosis_cards_cannot_carry_write_suggestions() {
        let (mut assist, id) = assist_with(AiRequestKind::Diagnosis);
        let err = assist
            .accept_card(&json!({"request_id": id, "summary": "x",
                "suggestions": [{"variable":"a","value":"1","reason":"r"}]}))
            .unwrap_err();
        assert!(err.contains("诊断"));
    }

    #[test]
    fn newer_request_replaces_older_and_cards_are_bounded() {
        let mut assist = AiAssist::default();
        for _ in 0..7 {
            let id = assist.post_request(AiRequestKind::Analysis, "t".into(), json!({}));
            assist
                .accept_card(&json!({"request_id": id, "summary": "ok"}))
                .unwrap();
        }
        assert_eq!(assist.cards.len(), MAX_CARDS);
        let first = assist.post_request(AiRequestKind::Analysis, "a".into(), json!({}));
        let second = assist.post_request(AiRequestKind::Analysis, "b".into(), json!({}));
        assert_ne!(first, second);
        assert!(
            assist
                .accept_card(&json!({"request_id": first, "summary": "x"}))
                .is_err()
        );
    }

    #[test]
    fn long_text_is_truncated() {
        let (mut assist, id) = assist_with(AiRequestKind::Analysis);
        let long = "长".repeat(MAX_SUMMARY_CHARS + 50);
        assist
            .accept_card(&json!({"request_id": id, "summary": long}))
            .unwrap();
        assert_eq!(
            assist.cards[0].summary.chars().count(),
            MAX_SUMMARY_CHARS + 1
        );
    }

    #[test]
    fn downsample_keeps_ends_and_bound() {
        let points: Vec<(f64, f64)> = (0..1000).map(|i| (i as f64, i as f64)).collect();
        let reduced = downsample(&points, 100);
        assert_eq!(reduced.len(), 100);
        assert_eq!(reduced[0], (0.0, 0.0));
        assert_eq!(reduced[99], (999.0, 999.0));
        assert_eq!(downsample(&points[..10], 100).len(), 10);
    }

    #[test]
    fn round_sig_keeps_significant_digits() {
        assert_eq!(round_sig(123.456, 4), 123.5);
        assert_eq!(round_sig(0.00123456, 3), 0.00123);
        assert_eq!(round_sig(0.0, 3), 0.0);
    }
}
