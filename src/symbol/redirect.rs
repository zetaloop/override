use super::*;
use crate::condition::{Case, guard};
use ra_ap_syntax::{SyntaxElement, TextRange};
use std::{collections::BTreeMap, rc::Rc};

struct Row {
    case: Rc<Case>,
    hits: Vec<Hit>,
    facts: BTreeMap<String, bool>,
}
impl Row {
    fn active(&self, site: &Location) -> bool {
        site.ancestors().iter().all(|n| self.case.active("", n))
    }
    fn hit(&self, site: &Location) -> Option<&Hit> {
        self.hits.iter().find(|h| h.at.same(site))
    }
}

pub(crate) fn redirect(selected: Selected<'_>, target: &str) -> Result<()> {
    if selected.position.is_some() || selected.flow != flow::Options::default() {
        return Err("symbol redirection has no insertion or extraction options".into());
    }
    let replacement = fragment::path(target, selected.source.edition)?;
    let rows = Case::each(&selected.location.conditions, |case| {
        let (src, scope) = selected.source.in_case(&selected.location, case);
        let hits = references(&src, &scope, &replacement)?;
        Ok(Row {
            case: case.clone(),
            hits,
            facts: case.caller_facts(),
        })
    })?
    .into_iter()
    .map(|(_, r)| r)
    .collect::<Vec<_>>();
    let mut refs = Vec::new();
    for r in rows.iter().flat_map(|r| r.hits.iter().map(|h| &h.at)) {
        if !refs.iter().any(|p: &Location| p.same(r)) {
            refs.push(r.clone())
        }
    }
    if refs.is_empty() {
        return Err("selected scope has no resolved references to the symbol".into());
    }
    refs.sort_by_key(|r| std::cmp::Reverse(r.range().start()));
    let mut groups = Vec::<Location>::new();
    let mut library = None;
    for r in &refs {
        let first = rows.iter().find_map(|row| row.hit(r)).unwrap();
        if rows
            .iter()
            .any(|row| row.active(r) && row.hit(r).is_none_or(|hit| hit.imports != first.imports))
        {
            if library.is_none() {
                library = Some(flow::Library::for_source(
                    selected.source,
                    &selected.location,
                )?);
            }
            let site = r
                .parents
                .first()
                .and_then(|f| f.tree.syntax().parent())
                .unwrap_or_else(|| r.node.clone());
            let host = site
                .ancestors()
                .find(|n| {
                    ast::Item::can_cast(n.kind())
                        || (library.as_ref().unwrap().import.is_none()
                            && ast::Expr::can_cast(n.kind()))
                })
                .ok_or_else(|| {
                    format!(
                        "no conditional Rust expression or item for `{}` at {:?}",
                        r.node,
                        r.range()
                    )
                })?;
            let host = r.at(host);
            if !groups
                .iter()
                .any(|h| h.range().contains_range(host.range()))
            {
                groups.retain(|h| !host.range().contains_range(h.range()));
                groups.push(host);
            }
        }
    }
    let mut work = refs
        .iter()
        .filter(|r| !groups.iter().any(|h| h.range().contains_range(r.range())))
        .map(|r| (r, false))
        .chain(groups.iter().map(|h| (h, true)))
        .collect::<Vec<_>>();
    work.sort_by_key(|(r, _)| std::cmp::Reverse(r.range().start()));
    let mut source = selected.source.clone();
    for (r, mixed) in work {
        if !mixed {
            write(
                &mut source,
                rows.iter().find_map(|row| row.hit(r)).unwrap(),
                &replacement,
                target,
            )?;
            continue;
        }
        let mut variants = Vec::new();
        for row in rows.iter().filter(|row| row.active(r)) {
            let mut changed = source.clone();
            for hit in refs
                .iter()
                .filter(|s| r.range().contains_range(s.range()))
                .filter_map(|s| row.hit(s))
            {
                write(&mut changed, hit, &replacement, target)?;
            }
            let end = changed.root.text_range().end()
                - (source.root.text_range().end() - r.range().end());
            let text = changed
                .root
                .text()
                .slice(TextRange::new(r.range().start(), end))
                .to_string();
            variants.push((&row.facts, text));
        }
        let mut choices = Vec::new();
        for (_, v) in &variants {
            if !choices.iter().any(|(_, s)| s == v) {
                let facts = variants.iter().map(|(f, s)| (*f, s == v));
                let when = guard(facts).ok_or_else(|| {
                    format!(
                        "`{}` at {:?} has different targets for the same caller cfg",
                        r.node,
                        r.range()
                    )
                })?;
                choices.push((when, v.clone()));
            }
        }
        current(&mut source, r)?.edit(|editor, node, edition| {
            if ast::Item::can_cast(node.kind()) {
                let mut parts = Vec::<SyntaxElement>::new();
                let indent = fragment::indentation(node);
                for (g, text) in &choices {
                    for it in fragment::file(text, edition)?
                        .children()
                        .filter(|n| ast::Item::can_cast(n.kind()))
                    {
                        let it = fragment::file(&format!("#[cfg({g})]\n{indent}{it}"), edition)?
                            .children()
                            .find(|n| ast::Item::can_cast(n.kind()))
                            .ok_or("conditional item has no declaration")?;
                        if !parts.is_empty() {
                            parts
                                .push(ast::make::tokens::whitespace(&format!("\n{indent}")).into());
                        }
                        parts.push(it.into());
                    }
                }
                editor.replace_with_many(node, parts);
            } else {
                let (_, last) = choices.pop().ok_or("no active symbol reference")?;
                let mut arms = choices
                    .into_iter()
                    .map(|(g, s)| format!("{g} => {{ {s} }}"))
                    .collect::<Vec<_>>();
                arms.push(format!("_ => {{ {last} }}"));
                let expr = fragment::expression(
                    &format!(
                        "{}::cfg_select!({})",
                        library.as_ref().unwrap().path,
                        arms.join(", ")
                    ),
                    edition,
                )?;
                editor.replace(node, expr.syntax());
            }
            Ok(())
        })?;
    }
    *selected.source = source;
    Ok(())
}
fn write(source: &mut Source, hit: &Hit, replacement: &ast::Path, target: &str) -> Result<()> {
    let reference = &hit.at;
    if ast::NameRef::can_cast(reference.node.kind()) {
        let mut selection = current(source, reference)?;
        let call = selection
            .location
            .node
            .parent()
            .ok_or("method name has no call")?;
        selection.location = selection.location.at(call);
        selection.redirect(
            &replacement
                .segment()
                .ok_or("target has no method name")?
                .to_string(),
        )?;
        return Ok(());
    }
    let arguments = ast::Path::cast(reference.node.clone())
        .filter(|path| resolve::path_name(path) == "Self")
        .and_then(|_| self_type(reference))
        .and_then(|(owner, path)| Some((owner, path.segment()?.generic_arg_list()?)))
        .filter(|_| {
            replacement
                .segment()
                .is_none_or(|segment| segment.generic_arg_list().is_none())
        })
        .map(|(owner, arguments)| resolve::type_text(source, &owner, arguments.syntax()))
        .transpose()?;
    let rewritten =
        arguments.map(|arguments| format!("{target}::{}", arguments.trim_start_matches("::")));
    let target = rewritten.as_deref().unwrap_or(target);
    let selection = current(source, reference)?;
    if !hit.imports.is_empty() {
        return selection.redirect_imports(hit.imports.iter().map(String::as_str), true);
    }
    selection.redirect(target)?;

    Ok(())
}
