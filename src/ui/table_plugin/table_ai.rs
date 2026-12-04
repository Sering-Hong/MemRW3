//! Table operations for the local AI interface. Each mutation mirrors the
//! matching GUI action and returns the same `PluginAction`s the GUI would emit,
//! so pool bindings and acquisition slots stay consistent.

use super::TablePluginState;
use crate::model::{VariablePool, VariableReadClass};
use crate::ui::plugin::{PluginAction, VariableCandidate};
use crate::ui::table_plugin::tree::TableNode;
use serde_json::{Value, json};

/// Leaves listed per call; deeper inspection goes through `list_variables`.
const MAX_LISTED_LEAVES: usize = 1000;

fn visit_leaves<'a>(
    node: &'a TableNode,
    root: &'a TableNode,
    out: &mut Vec<(&'a TableNode, &'a TableNode)>,
) {
    if node.leaf.is_some() {
        out.push((root, node));
    }
    for child in &node.children {
        visit_leaves(child, root, out);
    }
}

/// Selector given by the AI: a pool variable id or a full variable path.
pub enum Selector<'a> {
    Id(usize),
    Path(&'a str),
}

impl Selector<'_> {
    fn matches(&self, node: &TableNode) -> bool {
        match self {
            Selector::Id(id) => node
                .leaf
                .as_ref()
                .is_some_and(|leaf| leaf.variable_id == *id),
            Selector::Path(path) => node.source_name.eq_ignore_ascii_case(path),
        }
    }
}

/// Apply `f` to every node matching `selector` (a variable may appear in several
/// Table rows); a matched node's own subtree is handed to `f`, not searched again.
fn for_each_match(
    node: &mut TableNode,
    selector: &Selector<'_>,
    f: &mut dyn FnMut(&mut TableNode),
) -> usize {
    if selector.matches(node) {
        f(node);
        return 1;
    }
    node.children
        .iter_mut()
        .map(|child| for_each_match(child, selector, f))
        .sum()
}

fn contains_path(node: &TableNode, path: &str) -> bool {
    (node.leaf.is_some() && node.source_name.eq_ignore_ascii_case(path))
        || node.children.iter().any(|child| contains_path(child, path))
}

fn missing(selector: &Selector<'_>) -> String {
    match selector {
        Selector::Id(id) => format!("variable {id} is not in Table"),
        Selector::Path(path) => format!("{path} is not in Table"),
    }
}

impl TablePluginState {
    pub fn ai_list(&self, pool: &VariablePool) -> Value {
        let mut leaves = Vec::new();
        for root in &self.roots {
            visit_leaves(root, root, &mut leaves);
        }
        let total = leaves.len();
        let rows: Vec<_> = leaves
            .into_iter()
            .take(MAX_LISTED_LEAVES)
            .map(|(root, node)| {
                let leaf = node.leaf.as_ref().expect("visit_leaves only yields leaves");
                let var = pool.get(leaf.variable_id);
                json!({
                    "variable_id": leaf.variable_id,
                    "path": node.source_name,
                    "label": node.label,
                    "comment": node.comment,
                    "root": root.source_name,
                    "enabled": leaf.enabled,
                    "refresh_hz": leaf.refresh_hz,
                    "type": var.map(|v| v.ext_type.clone()),
                    "chart_enabled": var.is_some_and(|v| v.stream_readers > 0),
                })
            })
            .collect();
        json!({
            "roots": self.roots.iter().map(|r| json!({"path": r.source_name, "label": r.label, "comment": r.comment, "leaves": r.leaf_count()})).collect::<Vec<_>>(),
            "total_leaves": total,
            "leaves": rows,
            "note": "enabled=false stops table polling of that variable; chart_enabled means a Chart curve also streams it",
        })
    }

    /// Same checks and result as the "添加到 Table" button.
    pub fn ai_add(
        &mut self,
        candidate: &VariableCandidate,
        label: &str,
        comment: &str,
        pool: &mut VariablePool,
    ) -> Result<Value, String> {
        if self.roots.iter().any(|root| root.matches_root(candidate))
            || (candidate.is_readable()
                && self
                    .roots
                    .iter()
                    .any(|root| contains_path(root, &candidate.name)))
        {
            return Err(format!(
                "{} is already in Table; use set_variables_enabled to turn it on",
                candidate.name
            ));
        }
        let mut root =
            TableNode::from_candidate(candidate, label.to_owned(), pool, &mut self.next_node_id)?;
        if !comment.is_empty() {
            root.comment = comment.to_owned();
        }
        let leaves = root.leaf_count();
        self.roots.push(root);
        Ok(json!({"path": candidate.name, "leaves": leaves}))
    }

    /// Enable or disable table polling for matching leaves or whole groups.
    pub fn ai_set_enabled(
        &mut self,
        selectors: &[Selector<'_>],
        enabled: bool,
    ) -> Result<(usize, Vec<PluginAction>), String> {
        let mut changes = Vec::new();
        for selector in selectors {
            let matched: usize = self
                .roots
                .iter_mut()
                .map(|root| {
                    for_each_match(root, selector, &mut |node| {
                        node.set_enabled_recursive(enabled, &mut changes)
                    })
                })
                .sum();
            if matched == 0 {
                return Err(missing(selector));
            }
        }
        let count = changes.len();
        let actions = changes
            .into_iter()
            .map(|(var_id, enabled)| PluginAction::SetVariableEnabled {
                var_id,
                enabled,
                read_class: VariableReadClass::Latest,
            })
            .collect();
        Ok((count, actions))
    }

    /// Remove a top-level Table entry (as the row's delete button does).
    pub fn ai_remove_root(
        &mut self,
        selector: &Selector<'_>,
    ) -> Result<(String, Vec<PluginAction>), String> {
        let index = self
            .roots
            .iter()
            .position(|root| selector.matches(root))
            .ok_or("only a top-level Table entry can be removed; disable a field instead, or pass the root path")?;
        let root = self.roots.remove(index);
        let mut removals = Vec::new();
        root.collect_removals(&mut removals);
        let actions = removals
            .into_iter()
            .map(|(var_id, was_enabled)| PluginAction::RemoveVariable {
                var_id,
                was_enabled,
                read_class: VariableReadClass::Latest,
            })
            .collect();
        Ok((root.source_name, actions))
    }

    pub fn ai_set_refresh(&mut self, selectors: &[Selector<'_>], hz: u32) -> Result<usize, String> {
        if !(1..=60).contains(&hz) {
            return Err("refresh_hz must be 1..60".into());
        }
        fn apply(node: &mut TableNode, hz: u32, count: &mut usize) {
            if let Some(leaf) = &mut node.leaf {
                leaf.refresh_hz = hz;
                *count += 1;
            }
            for child in &mut node.children {
                apply(child, hz, count);
            }
        }
        let mut count = 0;
        for selector in selectors {
            let matched: usize = self
                .roots
                .iter_mut()
                .map(|root| for_each_match(root, selector, &mut |node| apply(node, hz, &mut count)))
                .sum();
            if matched == 0 {
                return Err(missing(selector));
            }
        }
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dwarf::types::ExtendType;

    fn leaf(name: &str, address: u64) -> VariableCandidate {
        VariableCandidate {
            label: name.rsplit('.').next().unwrap().into(),
            name: name.into(),
            address,
            ext_type: ExtendType::Float,
            size: 4,
            children: Vec::new(),
        }
    }

    fn group() -> VariableCandidate {
        VariableCandidate {
            label: "dial".into(),
            name: "dial".into(),
            address: 0x2000_0000,
            ext_type: ExtendType::Other,
            size: 8,
            children: vec![leaf("dial.kp", 0x2000_0000), leaf("dial.ki", 0x2000_0004)],
        }
    }

    #[test]
    fn add_enable_refresh_remove_round_trip_keeps_pool_consistent() {
        let mut pool = VariablePool::default();
        let mut table = TablePluginState::default();
        table.ai_add(&group(), "拨盘", "速度环", &mut pool).unwrap();
        assert!(table.ai_add(&group(), "", "", &mut pool).is_err());
        let list = table.ai_list(&pool);
        assert_eq!(list["total_leaves"], 2);
        assert_eq!(list["roots"][0]["comment"], "速度环");
        let kp = list["leaves"][0]["variable_id"].as_u64().unwrap() as usize;
        assert_eq!(pool.get(kp).unwrap().latest_readers, 1);

        let (count, actions) = table
            .ai_set_enabled(&[Selector::Path("dial.KP")], false)
            .unwrap();
        assert_eq!(count, 1);
        assert!(matches!(
            actions[0],
            PluginAction::SetVariableEnabled { enabled: false, .. }
        ));
        let (count, _) = table
            .ai_set_enabled(&[Selector::Path("dial.kp")], false)
            .unwrap();
        assert_eq!(count, 0, "already disabled leaves are not reported twice");
        let (count, _) = table
            .ai_set_enabled(&[Selector::Path("dial")], true)
            .unwrap();
        assert_eq!(count, 1);
        assert!(table.ai_set_enabled(&[Selector::Id(999)], true).is_err());

        assert_eq!(table.ai_set_refresh(&[Selector::Id(kp)], 30).unwrap(), 1);
        assert!(table.ai_set_refresh(&[Selector::Id(kp)], 0).is_err());
        use crate::ui::plugin::MemRWPlugin;
        assert_eq!(table.latest_refresh_hz(), Some(30));

        // A field already inside a group cannot be added again as its own row.
        assert!(
            table
                .ai_add(&leaf("dial.ki", 0x2000_0004), "", "", &mut pool)
                .is_err()
        );
        // Every row holding the variable is affected, not just the first one.
        let mut other = TablePluginState::default();
        other.ai_add(&group(), "", "", &mut pool).unwrap();
        let mut again = group();
        again.name = "dial_copy".into();
        let copy =
            TableNode::from_candidate(&again, "副本".into(), &mut pool, &mut other.next_node_id)
                .unwrap();
        other.roots.push(copy);
        let (count, _) = other
            .ai_set_enabled(&[Selector::Path("dial.ki")], false)
            .unwrap();
        assert_eq!(count, 2);

        assert!(table.ai_remove_root(&Selector::Path("dial.kp")).is_err());
        let (name, actions) = table.ai_remove_root(&Selector::Path("dial")).unwrap();
        assert_eq!(name, "dial");
        assert_eq!(actions.len(), 2);
        assert_eq!(table.ai_list(&pool)["total_leaves"], 0);
    }
}
