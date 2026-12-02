use std::collections::{BTreeMap, BTreeSet};

use ra_ap_syntax::{
    AstNode, SyntaxNode, ast,
    ast::{HasGenericParams, HasTypeBounds},
};

use crate::{Result, fragment, source::Location};

fn outer(node: &SyntaxNode) -> bool {
    !node.ancestors().any(|n| {
        ast::FnPtrType::can_cast(n.kind())
            || ast::ParenthesizedArgList::can_cast(n.kind())
            || ast::ForBinder::can_cast(n.kind())
            || ast::Lifetime::can_cast(node.kind())
                && n.children()
                    .filter_map(ast::ForBinder::cast)
                    .filter_map(|b| b.generic_param_list())
                    .any(|l| {
                        l.lifetime_params()
                            .filter_map(|p| p.lifetime())
                            .any(|v| v.syntax().text() == node.text())
                    })
    })
}

pub(super) fn output(text: String, signature: &ast::Fn, exit: &Location) -> Result<String> {
    let ty = fragment::ty(&text, exit.edition)?;
    let mut holes = Vec::new();
    for n in ty.syntax().descendants() {
        if !outer(&n) {
            continue;
        }
        if let Some(r) = ast::RefType::cast(n.clone())
            && r.lifetime().is_none()
            && let Some(amp) = r.amp_token()
        {
            holes.push((ra_ap_syntax::TextRange::empty(amp.text_range().end()), true));
        } else if ast::Lifetime::can_cast(n.kind()) && n.text() == "'_" {
            holes.push((n.text_range(), false));
        }
    }
    if holes.is_empty() {
        return Ok(text);
    }
    let params = signature
        .param_list()
        .ok_or("helper has no parameter list")?;
    let receiver = params.self_param().and_then(|s| {
        if s.amp_token().is_some() {
            return Some(s.lifetime());
        }
        let ast::Type::RefType(r) = s.ty()? else {
            return None;
        };
        Some(r.lifetime())
    });
    let lifetime =
        if let Some(lifetime) = receiver {
            lifetime.map(|l| l.to_string()).filter(|s| s != "'_")
        } else {
            let mut inputs = Vec::new();
            let types = params
                .params()
                .filter(|p| exit.available(p.syntax()))
                .filter_map(|p| p.ty())
                .chain(params.self_param().and_then(|s| s.ty()));
            for t in types {
                for n in t.syntax().descendants() {
                    if !outer(&n) {
                        continue;
                    }
                    if let Some(l) = ast::Lifetime::cast(n.clone()) {
                        inputs.push(Some(l.to_string()).filter(|s| s != "'_"));
                    } else if ast::RefType::cast(n).is_some_and(|r| r.lifetime().is_none()) {
                        inputs.push(None);
                    }
                }
            }
            if inputs.len() == 1 {
                inputs.pop().flatten()
            } else {
                let names = inputs.into_iter().collect::<Option<Vec<_>>>();
                Some(names.and_then(|n| common(signature, &n)).ok_or_else(|| format!(
                "the helper signature does not specify a common output lifetime for `{text}`",
            ))?)
            }
        };
    let Some(lifetime) = lifetime else {
        return Ok(text);
    };
    let mut rendered = ty.to_string();
    for (range, insert) in holes.into_iter().rev() {
        rendered.replace_range(
            std::ops::Range::<usize>::from(range - ty.syntax().text_range().start()),
            &if insert {
                format!("{lifetime} ")
            } else {
                lifetime.clone()
            },
        );
    }
    Ok(rendered)
}

fn common(signature: &ast::Fn, inputs: &[String]) -> Option<String> {
    let mut bounds = BTreeMap::<String, BTreeSet<String>>::new();
    let generics = signature.generic_param_list();
    let params = generics
        .iter()
        .flat_map(|l| l.lifetime_params())
        .map(|p| (p.lifetime(), p.type_bound_list()));
    let predicates = signature
        .where_clause()
        .into_iter()
        .flat_map(|w| w.predicates())
        .map(|p| (p.lifetime(), p.type_bound_list()));
    for (name, list) in params.chain(predicates).filter_map(|(n, l)| n.zip(l)) {
        bounds.entry(name.to_string()).or_default().extend(
            list.bounds()
                .filter_map(|b| b.lifetime())
                .map(|l| l.to_string()),
        );
    }
    let below = |name: &str| {
        let mut seen = BTreeSet::new();
        let mut pending = vec![name.to_owned()];
        while let Some(n) = pending.pop() {
            if seen.insert(n.clone())
                && let Some(shorter) = bounds.get(&n)
            {
                pending.extend(shorter.iter().cloned());
            }
        }
        seen
    };
    let mut input = inputs.iter().filter(|n| n.as_str() != "'static");
    let Some(first) = input.next() else {
        return (!inputs.is_empty()).then(|| "'static".into());
    };
    let mut candidates = below(first);
    for name in input {
        let reaches = below(name);
        candidates.retain(|n| reaches.contains(n));
    }
    candidates
        .iter()
        .find(|n| candidates.is_subset(&below(n)))
        .cloned()
}
