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

pub(crate) fn has_attribute(
    site: &crate::source::Location,
    decl: &crate::source::Location,
    matches: impl Fn(&ast::Meta) -> bool,
) -> bool {
    let default_case;
    let case = match &site.world {
        Some(case) => case.as_ref(),
        None => {
            default_case = Case::default();
            &default_case
        }
    };
    decl.node
        .children()
        .filter_map(ast::Attr::cast)
        .flat_map(|attr| attr.skip_cfg_attrs())
        .any(|meta| {
            matches(&meta)
                && meta
                    .syntax()
                    .ancestors()
                    .skip(1)
                    .take_while(|n| !ast::Attr::can_cast(n.kind()))
                    .filter_map(ast::CfgAttrMeta::cast)
                    .filter_map(|m| m.cfg_predicate())
                    .all(|p| case.enabled(&decl.krate, &Predicate::syntax(p, &mut |s| s)))
        })
}

type Key = (String, String);
pub(crate) type Facts = BTreeMap<Key, bool>;

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Configuration {
    pub facts: Facts,
    #[cfg(all(feature = "build", feature = "expand"))]
    pub site: Option<Rc<crate::expand::cargo::Site>>,
}

#[derive(Default, Debug)]
pub(crate) struct Case {
    pub configuration: Configuration,
    pub next: RefCell<Option<Key>>,
    #[cfg(feature = "expand")]
    pub requested: Rc<RefCell<std::collections::BTreeSet<Key>>>,
    #[cfg(feature = "expand")]
    pub sysroot: std::cell::Cell<bool>,
    #[cfg(feature = "expand")]
    pub fixed: RefCell<Facts>,
    #[cfg(feature = "expand")]
    pub impossible: std::cell::Cell<bool>,
    #[cfg(all(feature = "build", feature = "expand"))]
    pub sites: std::cell::OnceCell<Vec<Rc<crate::expand::cargo::Site>>>,
}

impl std::ops::Deref for Case {
    type Target = Configuration;
    fn deref(&self) -> &Configuration {
        &self.configuration
    }
}

impl Case {
    pub fn caller_facts(&self) -> BTreeMap<String, bool> {
        self.facts
            .iter()
            .filter(|((owner, atom), _)| {
                (owner.is_empty() || owner == self.platform(""))
                    && !atom.starts_with("target_triple=")
            })
            .map(|((_, a), &v)| (a.clone(), v))
            .collect()
    }
    #[cfg(feature = "expand")]
    pub fn has_cargo_site(&self) -> bool {
        #[cfg(feature = "build")]
        {
            self.site.is_some()
        }
        #[cfg(not(feature = "build"))]
        {
            false
        }
    }
    pub fn each<T>(
        scope: &[Configuration],
        mut run: impl FnMut(&Rc<Self>) -> Result<T>,
    ) -> Result<Vec<(Configuration, T)>> {
        let seeds = if scope.is_empty() {
            vec![Configuration::default()]
        } else {
            scope.to_vec()
        };
        let mut results = Vec::new();
        let mut pending: Vec<Self> = seeds
            .into_iter()
            .map(|configuration| Self {
                configuration,
                ..Self::default()
            })
            .collect();
        while let Some(seed) = pending.pop() {
            let case = Rc::new(seed);
            #[cfg(feature = "expand")]
            let edges = case.requested.borrow().len();
            #[cfg(feature = "expand")]
            let sysroot = case.sysroot.get();
            #[cfg(all(feature = "build", feature = "expand"))]
            let reachable = case.site.as_ref().is_none_or(|site| {
                for f in &site.target.required_features {
                    case.require("", format!("feature={f:?}"));
                }
                case.enabled("", &site.conditions)
            });
            #[cfg(not(all(feature = "build", feature = "expand")))]
            let reachable = true;
            let result = reachable.then(|| run(&case));
            #[cfg(all(feature = "build", feature = "expand"))]
            if let Some(sites) = case.sites.get()
                && !sites.is_empty()
            {
                pending.extend(sites.iter().map(|site| Self {
                    configuration: Configuration {
                        facts: case.facts.clone(),
                        site: Some(site.clone()),
                    },
                    ..Self::default()
                }));
                continue;
            }
            #[cfg(feature = "expand")]
            if (edges != case.requested.borrow().len() || sysroot != case.sysroot.get())
                && case.next.borrow().is_none()
            {
                pending.push(Self {
                    configuration: case.configuration.clone(),
                    requested: case.requested.clone(),
                    sysroot: case.sysroot.clone(),
                    ..Self::default()
                });
                continue;
            }
            #[cfg(feature = "expand")]
            if case.impossible.get() {
                continue;
            }
            if let Some(key) = case.next.take() {
                for v in [true, false] {
                    let mut configuration = case.configuration.clone();
                    configuration.facts.insert(key.clone(), v);
                    pending.push(Self {
                        configuration,
                        ..Self::default()
                    });
                }
            } else if let Some(result) = result {
                results.push((
                    case.configuration.clone(),
                    result.map_err(|e| case.configuration.error(e))?,
                ));
            }
        }
        Ok(results)
    }

    #[cfg(all(feature = "build", feature = "expand"))]
    pub fn discover(&self, source: &crate::Source) -> Result<bool> {
        let Some(input) = &source.input else {
            return Ok(true);
        };
        if self.site.is_some() {
            return Ok(true);
        }
        if self.sites.get().is_none() {
            let _ = self.sites.set(input.sites(source)?);
        }
        Ok(self.sites.get().unwrap().is_empty())
    }

    pub fn enabled(&self, owner: &str, p: &Predicate) -> bool {
        p.eval(&mut |a| {
            let key = self.key(owner, a);
            #[cfg(feature = "expand")]
            if let Some(&v) = self.fixed.borrow().get(&key) {
                return Ok(v);
            }
            if let Some(&v) = self.facts.get(&key) {
                return Ok(v);
            }
            if let Some((k, _)) = key.1.split_once('=')
                && matches!(
                    k,
                    "target_arch"
                        | "target_os"
                        | "target_env"
                        | "target_abi"
                        | "target_endian"
                        | "target_pointer_width"
                        | "target_vendor"
                        | "target_triple"
                        | "panic"
                )
                && self.facts.iter().any(|((unit, atom), v)| {
                    *v && unit == &key.0
                        && atom.split_once('=').is_some_and(|(other, _)| other == k)
                })
            {
                return Ok(false);
            }
            Err(key)
        })
        .unwrap_or_else(|key| {
            self.next.borrow_mut().get_or_insert(key);
            false
        })
    }

    pub fn platform(&self, owner: &str) -> &'static str {
        #[cfg(all(feature = "build", feature = "expand"))]
        if owner.is_empty()
            && self
                .site
                .as_ref()
                .is_some_and(|s| s.target.is_custom_build() || s.target.is_proc_macro())
        {
            return "host target";
        }
        if owner.ends_with(":host") || owner == "host target" {
            "host target"
        } else {
            "target"
        }
    }
    fn key(&self, owner: &str, atom: &str) -> Key {
        let name = atom.split_once('=').map_or(atom, |(k, _)| k);
        let atom = match atom {
            "unix" => "target_family=\"unix\"",
            "windows" => "target_family=\"windows\"",
            a => a,
        };
        let owner = if name.starts_with("target_") || matches!(name, "unix" | "windows") {
            self.platform(owner)
        } else {
            owner
        };
        (owner.into(), atom.into())
    }
    #[cfg(feature = "expand")]
    pub fn require(&self, owner: &str, atom: String) {
        let key = self.key(owner, &atom);
        if self.facts.get(&key) == Some(&false) {
            self.impossible.set(true);
        }
        self.fixed.borrow_mut().insert(key, true);
    }
    pub fn active(&self, owner: &str, node: &SyntaxNode) -> bool {
        node.children()
            .filter_map(ast::Attr::cast)
            .filter_map(|a| Predicate::meta(a.meta()?, &mut |s| s))
            .all(|p| self.enabled(owner, &p))
    }
}

impl Configuration {
    pub fn error(&self, error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
        #[cfg(all(feature = "build", feature = "expand"))]
        let site = self.site.as_ref().map(ToString::to_string);
        #[cfg(not(all(feature = "build", feature = "expand")))]
        let site = None;
        let context = site
            .into_iter()
            .chain(self.facts.iter().map(|((owner, atom), value)| {
                if owner.is_empty() {
                    format!("{atom}={value}")
                } else {
                    format!("{owner}: {atom}={value}")
                }
            }))
            .collect::<Vec<_>>();
        if context.is_empty() {
            error
        } else {
            format!("{}: {error}", context.join(", ")).into()
        }
    }
}
