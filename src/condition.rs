use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use ra_ap_syntax::{AstNode, Edition, SyntaxNode, ast, ast::AstToken};

use crate::{Result, fragment};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Predicate<T = String> {
    Atom(T),
    All(Vec<Self>),
    Any(Vec<Self>),
    Not(Box<Self>),
}

impl<T> Predicate<T> {
    pub fn syntax(p: ast::CfgPredicate, atom: &mut impl FnMut(String) -> T) -> Self {
        match &p {
            ast::CfgPredicate::CfgAtom(a) => match a.key() {
                Some(ast::CfgAtomKey::True) => return Self::All(Vec::new()),
                Some(ast::CfgAtomKey::False) => return Self::Any(Vec::new()),
                Some(ast::CfgAtomKey::Ident(key)) => {
                    if let Some(literal) = a.string_token().and_then(ast::String::cast)
                        && let Ok(value) = literal.value()
                    {
                        return Self::Atom(atom(format!("{key}={value:?}")));
                    }
                }
                None => {}
            },
            ast::CfgPredicate::CfgComposite(c) => {
                let mut parts = c.cfg_predicates().map(|p| Self::syntax(p, atom));
                match c.keyword().as_ref().map(|op| op.text()) {
                    Some("all") => return Self::All(parts.collect()),
                    Some("any") => return Self::Any(parts.collect()),
                    Some("not") => {
                        if let (Some(p), None) = (parts.next(), parts.next()) {
                            return Self::Not(Box::new(p));
                        }
                    }
                    _ => {}
                }
            }
        }
        Self::Atom(atom(fragment::spelling(p.syntax())))
    }

    pub fn meta(meta: ast::Meta, atom: &mut impl FnMut(String) -> T) -> Option<Self> {
        match meta {
            ast::Meta::CfgMeta(m) => Some(Self::syntax(m.cfg_predicate()?, atom)),
            ast::Meta::CfgAttrMeta(m) => {
                let inner: Vec<_> = m.metas().filter_map(|m| Self::meta(m, atom)).collect();
                if inner.is_empty() {
                    return None;
                }
                Some(Self::Any(vec![
                    Self::Not(Box::new(Self::syntax(m.cfg_predicate()?, atom))),
                    Self::All(inner),
                ]))
            }
            _ => None,
        }
    }

    pub fn eval<E: Ord>(
        &self,
        lookup: &mut impl FnMut(&T) -> std::result::Result<bool, E>,
    ) -> std::result::Result<bool, E> {
        match self {
            Self::Atom(k) => lookup(k),
            Self::Not(p) => Ok(!p.eval(lookup)?),
            Self::All(ps) | Self::Any(ps) => {
                let any = matches!(self, Self::Any(_));
                let mut unknown = None;
                for p in ps {
                    match p.eval(lookup) {
                        Ok(v) if v == any => return Ok(any),
                        Err(e) => {
                            unknown = unknown.max(Some(e));
                        }
                        _ => {}
                    }
                }
                unknown.map_or(Ok(!any), Err)
            }
        }
    }
}

impl Predicate {
    pub fn parse(text: &str, edition: Edition) -> Result<Self> {
        let tree = fragment::file(&format!("#[cfg({text})] struct S;"), edition)?;
        let meta = fragment::one::<ast::CfgMeta>(&tree)?;
        Ok(Self::syntax(
            meta.cfg_predicate().ok_or("expected a cfg predicate")?,
            &mut |s| s,
        ))
    }
}

type Key = (String, String);
pub(crate) type Facts = BTreeMap<Key, bool>;

#[derive(Default, Debug)]
pub(crate) struct Case {
    pub facts: Facts,
    pub next: RefCell<Option<Key>>,
}

impl Case {
    pub fn caller_facts(&self) -> BTreeMap<String, bool> {
        self.facts
            .iter()
            .filter(|((owner, _), _)| owner.is_empty())
            .map(|((_, a), &v)| (a.clone(), v))
            .collect()
    }
    pub fn each<T>(
        scope: &[Facts],
        mut run: impl FnMut(&Rc<Self>) -> Result<T>,
    ) -> Result<Vec<(Facts, T)>> {
        let mut pending = if scope.is_empty() {
            vec![Facts::new()]
        } else {
            scope.to_vec()
        };
        let mut results = Vec::new();
        while let Some(facts) = pending.pop() {
            let case = Rc::new(Self {
                facts,
                ..Self::default()
            });
            let result = run(&case);
            if let Some(key) = case.next.take() {
                for v in [true, false] {
                    let mut facts = case.facts.clone();
                    facts.insert(key.clone(), v);
                    pending.push(facts);
                }
            } else {
                let value = result.map_err(|err| {
                    if case.facts.is_empty() {
                        err
                    } else {
                        format!("{}: {err}", case.describe()).into()
                    }
                })?;
                results.push((case.facts.clone(), value));
            }
        }
        Ok(results)
    }

    pub fn enabled(&self, owner: &str, p: &Predicate) -> bool {
        p.eval(&mut |a| {
            let key = (owner.to_owned(), a.clone());
            self.facts.get(&key).copied().ok_or(key)
        })
        .unwrap_or_else(|key| {
            self.next.borrow_mut().get_or_insert(key);
            false
        })
    }

    pub fn active(&self, owner: &str, node: &SyntaxNode) -> bool {
        node.children()
            .filter_map(ast::Attr::cast)
            .filter_map(|a| Predicate::meta(a.meta()?, &mut |s| s))
            .all(|p| self.enabled(owner, &p))
    }

    pub fn describe(&self) -> String {
        self.facts
            .iter()
            .map(|((owner, atom), value)| {
                if owner.is_empty() {
                    format!("{atom}={value}")
                } else {
                    format!("{owner}: {atom}={value}")
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}
