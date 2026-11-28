use std::collections::HashMap;

use ra_ap_syntax::{AstNode, SyntaxNode, ast};

use crate::{Result, Source, condition::Predicate, source::Location};

type Condition = Predicate<Option<usize>>;

impl Condition {
    fn enabled(&self, facts: &[Flag], unknown: &mut Option<usize>) -> Option<bool> {
        self.eval(&mut |i| match *i {
            None => Ok(false),
            Some(i) => facts[i].value.ok_or(facts[i].shared.then_some(i)),
        })
        .inspect_err(|i| *unknown = unknown.or(*i))
        .ok()
    }
}

#[derive(Default)]
struct Flag {
    shared: bool,
    value: Option<bool>,
}

fn feasible<const N: usize>(
    required: &[&Condition],
    ranges: [(&[Condition], &[Condition]); N],
    facts: &mut [Flag],
) -> bool {
    let mut unknown = None;
    if required
        .iter()
        .any(|p| p.enabled(facts, &mut unknown) == Some(false))
    {
        return false;
    }
    for (p, a) in ranges {
        if p == a {
            continue;
        }
        let mut counts = |xs: &[Condition]| {
            xs.iter()
                .fold((0, 0), |(lo, hi), x| match x.enabled(facts, &mut unknown) {
                    Some(true) => (lo + 1, hi + 1),
                    Some(false) => (lo, hi),
                    None => (lo, hi + 1),
                })
        };
        let (pmin, pmax) = counts(p);
        let (amin, amax) = counts(a);
        if pmin > amax && !a.contains(&Condition::Atom(None)) || amin > pmax {
            return false;
        }
    }
    // Single-use flags vary independently. Only repeated flags can couple the two counts.
    let Some(k) = unknown else { return true };
    let found = [false, true].into_iter().any(|v| {
        facts[k].value = Some(v);
        feasible(required, ranges, facts)
    });
    facts[k].value = None;
    found
}

pub(super) fn corresponding(
    params: &[SyntaxNode],
    args: &[SyntaxNode],
    selected: &[usize],
    source: &Source,
    declaration: &Location,
    call: &Location,
) -> Result<Option<usize>> {
    if selected.is_empty() {
        return Ok(None);
    }
    let mut names = HashMap::<_, usize>::new();
    let mut facts = Vec::<Flag>::new();
    let mut condition = |node: &SyntaxNode, external: bool| {
        Condition::All(
            node.children()
                .filter_map(ast::Attr::cast)
                .filter_map(|a| a.meta())
                .filter_map(|m| {
                    Condition::meta(m, &mut |name| {
                        let owner = if external {
                            &declaration.krate
                        } else {
                            &call.krate
                        };
                        let value = source.world.as_ref().and_then(|c| {
                            (!external || !owner.is_empty())
                                .then(|| c.facts.get(&(owner.clone(), name.clone())).copied())
                                .flatten()
                        });
                        Some(
                            *names
                                .entry((external, name))
                                .and_modify(|i| facts[*i].shared = true)
                                .or_insert_with(|| {
                                    facts.push(Flag {
                                        value,
                                        ..Flag::default()
                                    });
                                    facts.len() - 1
                                }),
                        )
                    })
                })
                .collect(),
        )
    };
    let external = declaration.krate != call.krate
        || !source.roots().any(|r| &r.root == declaration.file_root());
    let params = params
        .iter()
        .map(|p| condition(p, external))
        .collect::<Vec<_>>();
    let args = args
        .iter()
        .map(|a| {
            if ast::RestPat::can_cast(a.kind()) {
                Condition::Atom(None)
            } else {
                condition(a, false)
            }
        })
        .collect::<Vec<_>>();
    if params == args {
        return match selected {
            [i] => Ok(Some(*i)),
            _ => Err("argument selection matches several parameters".into()),
        };
    }
    let scope = Condition::All(
        declaration
            .ancestors()
            .into_iter()
            .map(|n| (n, external))
            .chain(call.ancestors().into_iter().map(|n| (n, false)))
            .map(|(n, external)| condition(&n, external))
            .collect(),
    );
    // Both sides of a corresponding slot have the same active prefix and suffix lengths.
    let mut possible = |i: usize, j: usize| {
        feasible(
            &[&scope, &params[i], &args[j]],
            [
                (&params[..i], &args[..j]),
                (&params[i + 1..], &args[j + 1..]),
            ],
            &mut facts,
        )
    };
    let ambiguous = "conditional parameters do not identify a unique argument";
    let mut found = None;
    for &i in selected {
        for j in 0..args.len() {
            if Some(j) != found && possible(i, j) {
                if found.is_some() {
                    return Err(ambiguous.into());
                }
                found = Some(j);
            }
        }
    }
    if let Some(j) = found
        && (0..params.len()).any(|i| !selected.contains(&i) && possible(i, j))
    {
        return Err(ambiguous.into());
    }
    if found.is_none() && !feasible(&[&scope], [(&params, &args)], &mut facts) {
        return Err("call and declaration have different argument counts".into());
    }
    Ok(found)
}
