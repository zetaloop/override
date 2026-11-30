use ra_ap_syntax::{AstNode, Edition, TextRange, ast};

use super::{
    Action, Analysis, Contract, Edit,
    capture::{self, Usage},
    conditional::choose,
};
use crate::{Result, Source, expand::Invocation, fragment};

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
    source: &Source,
    signature: &ast::Fn,
    contract: &Contract,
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
        if let Some(mut replacement) = rewrite(source, signature, contract, &rows)? {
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

fn rewrite(
    source: &Source,
    signature: &ast::Fn,
    contract: &Contract,
    rows: &[Row<'_>],
) -> Result<Option<String>> {
    let (_, call, _) = rows[0];
    if rows.iter().all(|(_, c, views)| {
        c.views
            .clone()
            .all(|v| views.get(v).is_none_or(Vec::is_empty))
    }) {
        return Ok(None);
    }
    if let Some(text) = projection(rows)? {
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
    let needs_semicolon = call.statement() && !call.has_semicolon();
    if groups.len() == 1 {
        let mut text = wrap(source, signature, contract, rows)?;
        if needs_semicolon {
            text.push(';');
        }
        return Ok(Some(text));
    }
    let mut group_texts = Vec::new();
    for group in groups {
        let (projected, text) = match projection(&group)? {
            Some(text) => (true, text),
            None => (false, wrap(source, signature, contract, &group)?),
        };
        group_texts.push((group, projected, text));
    }
    if group_texts.windows(2).all(|pair| pair[0].2 == pair[1].2) {
        let (_, projected, mut text) = group_texts.pop().unwrap();
        if !projected && needs_semicolon {
            text.push(';');
        }
        return Ok(Some(text));
    }
    let mut choices = Vec::new();
    for (group, _, mut text) in group_texts {
        if call.statement() {
            text.push(';');
        }
        choices.extend(group.into_iter().map(|(a, _, _)| (a, text.clone())));
    }
    let mut selected =
        choose(&choices).ok_or("macro alternatives have no distinguishing caller cfg")?;
    if needs_semicolon {
        selected.push(';');
    }
    Ok(Some(selected))
}

fn projection(rows: &[Row<'_>]) -> Result<Option<String>> {
    let (_, call, _) = rows[0];
    let mut common = Vec::<Edit>::new();
    let mut compatible = true;
    let plans: Vec<_> = rows
        .iter()
        .map(|(a, c, views)| {
            let plan = a.macros.project_call(c.views.clone(), views, &[]);
            if let Ok(edits) = &plan {
                for e in edits {
                    if let Some(other) = common.iter().find(|p| p.token == e.token) {
                        compatible &= other == e;
                    } else {
                        common.push(e.clone());
                    }
                }
            } else {
                compatible = false;
            }
            plan
        })
        .collect();
    if compatible
        && rows.iter().zip(&plans).all(|((a, c, views), own)| {
            own.as_ref().is_ok_and(|v| v.len() == common.len())
                || a.macros
                    .project_call(c.views.clone(), views, &common)
                    .is_ok()
        })
    {
        return Ok(Some(call.text(&common)?));
    }
    Ok(None)
}

fn wrap(
    source: &Source,
    signature: &ast::Fn,
    contract: &Contract,
    rows: &[Row<'_>],
) -> Result<String> {
    let (_, call, _) = rows[0];
    let mut return_exit = None;
    for &(a, c, _) in rows {
        if let Some((_, node)) = a.macros.crossings.iter().find(|(v, _)| c.views.contains(v)) {
            return Err(a.error(
                format!(
                    "`{}` at {:?} cannot carry `{node}` across its own execution scope",
                    c.call(),
                    c.range()?
                )
                .into(),
            ));
        }
        for j in a.jumps.iter().filter(|j| c.views.contains(&j.view)) {
            if !matches!(j.action, Action::Return) {
                return Err(a.error(format!("`{}` jumps outside the macro", c.call()).into()));
            }
            return_exit = contract
                .exits
                .iter()
                .find(|e| e.matches(&j.action, &j.target));
        }
    }
    let exit = return_exit.ok_or("macro rewrites disagree without a common return destination")?;
    if signature.const_token().is_some() || source.edition < Edition::Edition2018 {
        return Err(format!(
            "carrying the return from `{}` needs an async block at this call site",
            call.call()
        )
        .into());
    }
    let usage = capture::usage(source, rows)?;
    let mut used = String::new();
    super::append_sources(source, &mut used);
    used.push_str(&signature.to_string());
    for u in &contract.uses {
        used.push_str(u);
    }
    for &(a, c, _) in rows {
        capture::check(source, a, c, usage)?;
        for (_, _, _, n) in a.macros.trees(c.views.clone()) {
            used.push_str(&n.to_string());
        }
    }
    #[cfg(feature = "build")]
    let cargo_scope = if source.input.is_some() {
        call.site
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .and_then(|owner| {
                crate::expand::Scope::new(source, &call.site.at(owner.syntax().clone()))
                    .ok()
                    .flatten()
            })
    } else {
        None
    };
    let call_range = call.site.range();
    let in_cargo_scope = |candidate: &str| {
        #[cfg(feature = "build")]
        if let Some(s) = &cargo_scope {
            return s.has_value(call_range, candidate);
        }
        let _ = (candidate, call_range);
        false
    };
    let fresh = |base: &str| {
        let mut name = base.to_owned();
        while used.contains(&name) || in_cargo_scope(&name) {
            name.insert(0, '_');
        }
        name
    };
    let slot = fresh("normal");
    let exit_var = fresh("exit");
    let outcome = fresh("outcome");
    let future = fresh("future");
    let raw = call.text(&[])?;
    let early = contract.wrap_exit(exit, &exit_var);
    let poll = |body: &str| {
        format!(
            "::core::future::Future::poll(::core::pin::pin!(async {{ {body} }}), &mut ::core::task::Context::from_waker(::core::task::Waker::noop()))"
        )
    };
    if usage == Usage::Statement {
        let body = format!(
            "let mut {slot} = true; if ::core::mem::take(&mut {slot}) {{ {raw}; }} ::core::future::pending().await"
        );
        return Ok(format!(
            "match {} {{ ::core::task::Poll::Ready({exit_var}) => return {early}, ::core::task::Poll::Pending => (), }}",
            poll(&body)
        ));
    }
    let borrow = match usage {
        Usage::Shared => "&",
        Usage::Mutable => "&mut ",
        _ => "",
    };
    let body = format!(
        "{slot} = ::core::option::Option::Some(match {slot} {{ ::core::option::Option::None => {borrow}{raw}, ::core::option::Option::Some(_) => ::core::future::pending().await, }}); ::core::future::pending().await"
    );
    let deref = if borrow.is_empty() { "" } else { "*" };
    let result = format!(
        "{deref}{{ let mut {slot} = ::core::option::Option::None; let {outcome} = {{ let mut {future} = ::core::pin::pin!(async {{ {body} }}); ::core::future::Future::poll(::core::pin::Pin::as_mut(&mut {future}), &mut ::core::task::Context::from_waker(::core::task::Waker::noop())) }}; match {outcome} {{ ::core::task::Poll::Ready({exit_var}) => return {early}, ::core::task::Poll::Pending => ::core::option::Option::unwrap({slot}), }} }}"
    );
    let expression = fragment::expression(&result, source.edition)?;
    let node = call
        .site
        .node
        .parent()
        .ok_or("macro expression has no context")?;
    Ok(
        if node.parent().is_some_and(|p| {
            expression.needs_parens_in_place_of(&p, &node)
                || expression.is_block_like()
                    && ast::BinExpr::cast(p)
                        .and_then(|b| b.lhs())
                        .is_some_and(|lhs| lhs.syntax() == &node)
        }) {
            format!("({result})")
        } else {
            result
        },
    )
}
