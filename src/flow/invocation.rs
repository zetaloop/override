use ra_ap_syntax::{AstNode, TextRange, ast};

use super::{Analysis, Edit, conditional::choose};
use crate::{Result, expand::Invocation};

pub(super) type Row<'a> = (&'a Analysis, &'a Invocation, &'a [Vec<Edit>]);

impl Invocation {
    pub(super) fn call(&self) -> ast::MacroCall {
        ast::MacroCall::cast(self.site.node.clone()).unwrap()
    }

    pub(super) fn range(&self) -> Result<TextRange> {
        let call = self.call();
        Ok(TextRange::new(
            call.path()
                .ok_or("macro has no path")?
                .syntax()
                .text_range()
                .start(),
            call.token_tree()
                .ok_or("macro has no input")?
                .syntax()
                .text_range()
                .end(),
        ))
    }

    fn text(&self, writes: &[Edit]) -> Result<String> {
        let range = self.range()?;
        let mut s = self
            .site
            .node
            .text()
            .slice(range - self.site.node.text_range().start())
            .to_string();
        let mut edits: Vec<_> = writes.iter().collect();
        edits.sort_unstable_by_key(|e| std::cmp::Reverse(e.token.text_range().start()));
        for e in edits {
            s.replace_range(
                std::ops::Range::<usize>::from(e.token.text_range() - range.start()),
                &e.text(),
            );
        }
        Ok(s)
    }

    pub(super) fn statement(&self) -> bool {
        self.call().semicolon_token().is_some()
            || self
                .site
                .node
                .parent()
                .and_then(|n| {
                    if ast::MacroExpr::can_cast(n.kind()) {
                        n.parent()
                    } else {
                        Some(n)
                    }
                })
                .is_some_and(|p| {
                    ast::ExprStmt::can_cast(p.kind())
                        || ast::StmtList::cast(p).is_some_and(|s| {
                            s.tail_expr().is_none_or(|e| {
                                !e.syntax()
                                    .text_range()
                                    .contains_range(self.site.node.text_range())
                            })
                        })
                })
    }

    fn has_semicolon(&self) -> bool {
        self.call().semicolon_token().is_some()
            || self
                .site
                .node
                .parent()
                .and_then(|n| {
                    if ast::MacroExpr::can_cast(n.kind()) {
                        n.parent()
                    } else {
                        Some(n)
                    }
                })
                .and_then(ast::ExprStmt::cast)
                .is_some_and(|s| s.semicolon_token().is_some())
    }
}

pub(super) fn calls(
    root: &str,
    cases: &[&Analysis],
    encoded: &[Vec<Vec<Edit>>],
    direct: &mut Vec<Edit>,
) -> Result<Vec<(TextRange, String)>> {
    if encoded
        .iter()
        .all(|views| views.iter().skip(1).all(Vec::is_empty))
    {
        return Ok(Vec::new());
    }
    let mut calls = std::collections::BTreeMap::<_, Vec<_>>::new();
    for (&a, views) in cases.iter().zip(encoded) {
        for c in &a.macros.calls {
            let r = c.range()?;
            calls
                .entry((r.start(), r.end()))
                .or_default()
                .push((a, c, views.as_slice()));
        }
    }
    let mut writes = Vec::new();
    for ((start, end), rows) in calls {
        let range = TextRange::new(start, end);
        if let Some(mut replacement) = rewrite(root, &rows)? {
            // A surrounding jump can wrap a macro's first and last tokens as its operand.
            direct.retain(|e| {
                let r = e.token.text_range();
                if !range.contains_range(r) {
                    return true;
                }
                if r.start() == range.start() {
                    replacement.insert_str(0, &e.before)
                }
                if r.end() == range.end() {
                    replacement.push_str(&e.after)
                }
                false
            });
            writes.push((range, replacement));
        }
    }
    Ok(writes)
}

fn rewrite(root: &str, rows: &[Row<'_>]) -> Result<Option<String>> {
    let (_, call, _) = rows[0];
    if rows.iter().all(|(_, c, views)| {
        c.views
            .clone()
            .all(|v| views.get(v).is_none_or(Vec::is_empty))
    }) {
        return Ok(None);
    }
    if let Ok(text) = projection(rows) {
        return Ok(Some(text));
    }
    let mut groups: Vec<Vec<Row<'_>>> = Vec::new();
    for &row in rows {
        let mut joined = vec![row];
        groups.retain(|g| {
            let overlap = g.iter().any(|(a, _, _)| {
                a.facts
                    .iter()
                    .all(|(k, v)| row.0.facts.get(k).is_none_or(|w| w == v))
            });
            if overlap {
                joined.extend_from_slice(g);
            }
            !overlap
        });
        groups.push(joined);
    }
    let mut choices = Vec::new();
    for group in groups {
        let text = projection(&group).map_err(|why| {
            let detail = group
                .iter()
                .flat_map(|(a, c, _)| {
                    a.jumps
                        .iter()
                        .filter(|j| c.views.contains(&j.view))
                        .map(|j| a.macros.exit_origin(j.view, &j.location.node))
                })
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
                .join("; ");
            format!(
                "cannot redirect an exit of `{}` at {:?}: {why}; {detail}",
                call.call(),
                call.site.range()
            )
        })?;
        let text = if call.statement() {
            format!("{text};")
        } else {
            text
        };
        choices.extend(group.into_iter().map(|(a, _, _)| (a, text.clone())));
    }
    let mut selected =
        choose(&choices, root).ok_or("macro alternatives have no distinguishing caller cfg")?;
    if call.statement() && !call.has_semicolon() {
        selected.push(';');
    }
    Ok(Some(selected))
}

fn projection(rows: &[Row<'_>]) -> Result<String> {
    let (_, call, _) = rows[0];
    let mut common = Vec::<Edit>::new();
    let mut counts = Vec::new();
    for (a, c, views) in rows {
        let edits = a.macros.project_call(c.views.clone(), views, &[])?;
        counts.push(edits.len());
        for e in edits {
            if let Some(previous) = common.iter().find(|old| old.token == e.token) {
                if previous != &e {
                    return Err("the same argument needs different rewrites".into());
                }
            } else {
                common.push(e);
            }
        }
    }
    for ((a, c, views), n) in rows.iter().zip(counts) {
        if n != common.len() {
            a.macros.project_call(c.views.clone(), views, &common)?;
        }
    }
    call.text(&common)
}
