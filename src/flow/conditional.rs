use super::{Analysis, Contract, Edit, camel};
use crate::{Result, Selected, condition::Case, fragment};
use ra_ap_syntax::{TextRange, ast, ast::HasName};
use std::collections::BTreeMap;

type Terms = BTreeMap<String, bool>;

fn guard(cases: &[&Analysis], present: impl Fn(&Analysis) -> bool) -> Option<String> {
    let (yes, no): (Vec<&Analysis>, _) = cases.iter().copied().partition(|a| present(a));
    if no.is_empty() {
        return Some(String::new());
    }
    let disjoint = |term: &Terms| {
        no.iter().all(|a| {
            term.iter()
                .any(|(k, v)| a.facts.get(k).is_some_and(|w| w != v))
        })
    };
    let mut terms = Vec::<Terms>::new();
    for a in yes {
        let mut term = a.facts.clone();
        if !disjoint(&term) {
            return None;
        }
        for (k, &v) in &a.facts {
            term.remove(k);
            if !disjoint(&term) {
                term.insert(k.clone(), v);
            }
        }
        if !terms.contains(&term) {
            terms.push(term)
        }
    }
    fn join(op: &str, mut strings: Vec<String>) -> String {
        if strings.len() == 1 {
            strings.pop().unwrap()
        } else {
            format!("{op}({})", strings.join(", "))
        }
    }
    Some(join(
        "any",
        terms
            .into_iter()
            .map(|t| {
                join(
                    "all",
                    t.into_iter()
                        .map(|(a, v)| if v { a } else { format!("not({a})") })
                        .collect(),
                )
            })
            .collect(),
    ))
}

fn attribute(condition: String) -> String {
    if condition.is_empty() {
        condition
    } else {
        format!("#[cfg({condition})] ")
    }
}

pub(super) fn choose(rows: &[(&Analysis, String)], root: &str) -> Option<String> {
    let mut choices = Vec::new();
    for (_, s) in rows {
        if !choices.contains(&s) {
            choices.push(s);
        }
    }
    let last = choices.pop()?;
    if choices.is_empty() {
        return Some(last.clone());
    }
    let cases = rows.iter().map(|(a, _)| *a).collect::<Vec<_>>();
    let mut arms = Vec::new();
    for s in choices {
        let g = guard(&cases, |a| {
            rows.iter().any(|(r, t)| std::ptr::eq(a, *r) && t == s)
        })?;
        arms.push(format!("{g} => {{ {s} }}"));
    }
    arms.push(format!("_ => {{ {last} }}"));
    Some(format!("{root}::cfg_select!({})", arms.join(", ")))
}

impl Contract {
    fn from_cases(
        source: &crate::Source,
        location: &crate::source::Location,
        signature: &ast::Fn,
        region: &[ra_ap_syntax::SyntaxElement],
        cases: &[&Analysis],
        library: Option<&super::library::Library>,
    ) -> Result<Self> {
        use ra_ap_syntax::AstNode;
        let mut common = Self {
            name: format!(
                "{}Exit",
                camel(
                    signature
                        .name()
                        .ok_or("extracted function has no name")?
                        .text()
                )
            ),
            ..Self::default()
        };
        let mut uses = Vec::new();
        for a in cases {
            for exit in &a.exits {
                if !common
                    .exits
                    .iter()
                    .any(|e| e.matches(&exit.action, &exit.target))
                {
                    common.exits.push(exit.clone())
                }
            }
            if let Some(c) = &a.container {
                if common.container.as_ref().is_some_and(|old| old != c) {
                    return Err("propagation has different return containers under cfg".into());
                }
                common.container = Some(c.clone());
            }
            for u in &a.uses {
                if !uses.contains(u) {
                    uses.push(u.clone());
                }
            }
        }
        if let Some(library) = library {
            common.root.clone_from(&library.path);
            common.import.clone_from(&library.import);
        }
        for e in &mut common.exits {
            let variants = cases
                .iter()
                .filter_map(|&a| {
                    Some((
                        a,
                        a.exits
                            .iter()
                            .find(|j| e.matches(&j.action, &j.target))?
                            .ty
                            .as_deref(),
                    ))
                })
                .collect::<Vec<_>>();
            if variants.iter().any(|(_, ty)| ty.is_some()) {
                let rows = variants
                    .into_iter()
                    .map(|(a, ty)| (a, ty.unwrap_or("()").to_owned()))
                    .collect::<Vec<_>>();
                e.ty = Some(
                    choose(&rows, &common.root)
                        .ok_or("exit types cannot be distinguished by a caller cfg")?,
                );
            }
        }
        for u in uses {
            let g = guard(cases, |a| a.uses.contains(&u)).ok_or_else(|| {
                format!("the import `{u}` depends on a condition outside the calling crate")
            })?;
            let attr = attribute(g);
            common.uses.push(if u.starts_with(attr.trim_end()) {
                u
            } else {
                format!("{attr}{u}")
            });
        }
        if let [exit] = common.exits.as_slice() {
            common.ty = exit.ty.clone().unwrap_or_else(|| "()".into())
        } else if !common.exits.is_empty() {
            for e in &mut common.exits {
                e.guard = attribute(
                    guard(cases, |a| {
                        a.exits.iter().any(|j| j.matches(&e.action, &e.target))
                    })
                    .unwrap_or_default(),
                );
            }
            let types = cases
                .iter()
                .map(|&a| {
                    let types = common
                        .exits
                        .iter()
                        .filter(|e| {
                            e.guard.is_empty()
                                || a.exits.iter().any(|j| j.matches(&e.action, &e.target))
                        })
                        .filter_map(|e| e.ty.as_deref())
                        .collect::<Vec<_>>();
                    (
                        a,
                        if types.is_empty() {
                            common.name.clone()
                        } else {
                            format!("{}<{}>", common.name, types.join(", "))
                        },
                    )
                })
                .collect::<Vec<_>>();
            common.ty = choose(&types, common.root())
                .ok_or("exit value types cannot be distinguished by a caller cfg")?;
        }
        if super::needs_names(
            !common.exits.is_empty(),
            cases.iter().any(|a| !a.bindings.is_empty()),
            region,
        ) {
            common.names.sources(source);
            common.names.collect(signature.syntax());
            for u in &common.uses {
                common.names.collect(&fragment::file(u, source.edition)?);
            }
            #[cfg(feature = "expand")]
            for a in cases {
                if let Some(names) = &a.names {
                    common.names.0.extend(names.iter().cloned());
                } else if let Some(first) = region.first() {
                    // A different configuration can introduce a match in this caller too.
                    let worlds = a
                        .world
                        .as_deref()
                        .map(|w| std::slice::from_ref(&w.configuration))
                        .unwrap_or(&location.conditions);
                    for (_, names) in Case::each(worlds, |case| {
                        let (src, at) = source.in_case(location, case);
                        let graph = crate::expand::CallGraph::for_source(&src, &at)?;
                        Ok(a.macros.names_in(graph.as_ref(), &at, first.text_range()))
                    })? {
                        common.names.0.extend(names)
                    }
                }
                for call in &a.macros.calls {
                    for (_, _, _, root) in a.macros.trees(call.views.clone()) {
                        common.names.collect(root);
                    }
                }
            }
        }
        #[cfg(not(feature = "expand"))]
        let _ = location;
        Ok(common)
    }

    fn writes(
        &self,
        source: &crate::Source,
        signature: &ast::Fn,
        cases: &[&Analysis],
    ) -> Result<Vec<(TextRange, String)>> {
        let mut direct = Vec::<Edit>::new();
        let encoded = cases
            .iter()
            .map(|a| a.encode(self))
            .collect::<Result<Vec<_>>>()?;
        for views in &encoded {
            for e in &views[0] {
                if let Some(old) = direct.iter().find(|v| v.token == e.token) {
                    if old != e {
                        return Err(format!(
                            "conditional exits need different edits at {:?}",
                            e.token.text_range()
                        )
                        .into());
                    }
                } else {
                    direct.push(e.clone());
                }
            }
        }
        for (&a, views) in cases.iter().zip(&encoded) {
            for e in &direct {
                if !views[0].contains(e)
                    && e.token.parent().is_some_and(|n| {
                        a.world
                            .as_ref()
                            .is_none_or(|w| n.ancestors().all(|n| w.active("", &n)))
                    })
                {
                    return Err(a.error(
                        format!("conditional exits disagree at {:?}", e.token.text_range()).into(),
                    ));
                }
            }
        }
        #[cfg(feature = "expand")]
        let mut writes =
            super::invocation::calls(source, signature, self, cases, &encoded, &mut direct)?;
        #[cfg(not(feature = "expand"))]
        let mut writes = {
            let _ = (source, signature);
            Vec::new()
        };
        writes.extend(direct.into_iter().map(|e| (e.token.text_range(), e.text())));
        Ok(writes)
    }
}

impl Analysis {
    pub(super) fn error(&self, e: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
        match &self.world {
            Some(case) => case.configuration.error(e),
            None => e,
        }
    }
}

impl Selected<'_> {
    pub fn extract(self, signature: &str, arguments: &[&str]) -> Result<()> {
        let signature = fragment::signature(signature, self.source.edition)?;
        let region = self.extraction_region()?;
        let mut library = None;
        let cases = Case::each(&self.location.conditions, |case| {
            let (source, location) = self.source.in_case(&self.location, case);
            if !location.available(&location.node) {
                return Ok(None);
            }
            Ok(Some(Analysis::new(
                &source,
                &location,
                &region,
                &signature,
                &self,
                &mut library,
            )?))
        })?;
        let cases = cases
            .into_iter()
            .filter_map(|(c, a)| Some((c, a?)))
            .collect::<Vec<_>>();
        if cases.is_empty() {
            let a = Analysis::new(
                self.source,
                &self.location,
                &region,
                &signature,
                &self,
                &mut library,
            )?;
            let common = Contract::from_cases(
                self.source,
                &self.location,
                &signature,
                &region,
                &[&a],
                library.as_ref(),
            )?;
            let writes = common.writes(self.source, &signature, &[&a])?;
            return self.extract_one(&signature, arguments, &region, &a, &common, &writes);
        }
        let analyses: Vec<_> = cases.iter().map(|(_, a)| a).collect();
        let common = Contract::from_cases(
            self.source,
            &self.location,
            &signature,
            &region,
            &analyses,
            library.as_ref(),
        )?;
        let writes = common.writes(self.source, &signature, &analyses)?;
        let mut output = None;
        for (facts, a) in cases {
            for (_, s) in Case::each(&[facts], |case| {
                let (mut source, location) = self.source.in_case(&self.location, case);
                Selected {
                    source: &mut source,
                    location,
                    flow: self.flow.clone(),
                    position: self.position.clone(),
                }
                .extract_one(&signature, arguments, &region, &a, &common, &writes)?;
                source.world = None;
                source.module.clone_from(&self.source.module);
                source.edition = self.source.edition;
                Ok(source)
            })? {
                if output.as_ref().is_some_and(|o: &crate::Source| {
                    o.root != s.root && o.to_string() != s.to_string()
                }) {
                    return Err(
                        "conditional declarations require different helper or call syntax".into(),
                    );
                }
                output = Some(s);
            }
        }
        *self.source = output.ok_or("no active extraction context")?;
        Ok(())
    }
}
