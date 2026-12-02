use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, Edition, ast,
    ast::{HasArgList, HasGenericArgs, HasName},
};

use crate::{
    Result, fragment,
    source::Location,
    symbol::{self, Binding, Namespace},
};

use super::{ident, path_name};

#[derive(Clone)]
pub(crate) struct Target {
    owner: ast::Type,
    trait_: Option<ast::Path>,
    name: String,
}

impl Target {
    pub fn qualifier(&self) -> String {
        match &self.trait_ {
            Some(t) => format!("<{} as {t}>", self.owner),
            None => format!("<{}>", self.owner),
        }
    }
    pub fn path(&self) -> String {
        let owner = self
            .trait_
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| self.owner.to_string());
        format!("{owner}::{}", self.name)
    }

    pub(crate) fn declaration(
        &self,
        source: &crate::Source,
        at: &Location,
    ) -> Result<Option<Location>> {
        let call =
            ast::MethodCallExpr::cast(at.node.clone()).ok_or("expected a bound method call")?;
        let args = call
            .arg_list()
            .ok_or("method has no arguments")?
            .args()
            .map(|e| e.to_string());
        let receiver = call.receiver().ok_or("method has no receiver")?.to_string();
        let args = std::iter::once(receiver)
            .chain(args)
            .collect::<Vec<_>>()
            .join(", ");
        let generics = call
            .generic_arg_list()
            .map(|a| a.to_string())
            .unwrap_or_default();
        source.call_model(
            at,
            Some(&format!(
                "{}::{}{generics}({args})",
                self.qualifier(),
                self.name
            )),
        )
    }

    pub fn trait_import<'a>(
        &self,
        defs: &[Location],
        at: &'a Location,
        parents: impl Iterator<Item = &'a Location> + Clone,
        imports: &[(Location, ast::UseTree)],
    ) -> Option<(Binding, String)> {
        let p = self.trait_.as_ref()?;
        let scopes = std::iter::once(at).chain(parents);
        trait_binding(defs, scopes.clone().last()?, p, scopes, imports)
    }

    pub fn parse(path: &str, name: &str, edition: Edition) -> Result<Self> {
        let path = fragment::path(path, edition)?;
        let method = path
            .segment()
            .and_then(|s| s.name_ref())
            .ok_or("expected a method name")?;
        if ident(method.text()) != ident(name) {
            return Err(format!("`{path}` does not name the selected method `{name}`").into());
        }
        let owner = path
            .qualifier()
            .ok_or("a method binding requires its owning type")?;
        let (owner, trait_) = if let Some(anchor) = owner.segment().and_then(|s| s.type_anchor()) {
            (
                anchor
                    .self_ty()
                    .ok_or("method binding has no receiver type")?,
                anchor.trait_().and_then(|t| t.path()),
            )
        } else {
            (fragment::ty(&owner.to_string(), edition)?, None)
        };
        Ok(Self {
            owner,
            trait_,
            name: name.into(),
        })
    }
}

pub(crate) fn associated_call(
    source: &crate::Source,
    at: &Location,
    call: &ast::MethodCallExpr,
    suffix: &str,
) -> Result<String> {
    let name = call.name_ref().ok_or("method has no name")?;
    if let Some(target) = source.bound(at, name.syntax().text_range()) {
        return Ok(format!("{}::{suffix}", target.qualifier()));
    }
    if let Some(decl) = &at.declaration
        && let Some(i) = decl.ancestors().into_iter().find_map(ast::Impl::cast)
        && !i
            .syntax()
            .children()
            .any(|n| ast::GenericParamList::can_cast(n.kind()))
    {
        let site = decl.at(i.syntax().clone());
        let owner = super::type_text(
            source,
            &site,
            i.self_ty().ok_or("impl has no self type")?.syntax(),
            &[],
        );
        return Ok(if let Some(t) = i.trait_() {
            format!(
                "<{owner} as {}>::{suffix}",
                super::type_text(source, &site, t.syntax(), &[])
            )
        } else {
            format!("<{owner}>::{suffix}")
        });
    }
    let cases =
        crate::condition::Case::each(&at.conditions, |case| {
            #[cfg(feature = "build")]
            if !case.discover(source)? {
                return Ok(None);
            }
            let (source, loc) = source.in_case(at, case);
            let owner = crate::expand::CallGraph::for_source(&source, &loc)?
                .and_then(|g| g.qualifier(&loc));
            if owner.is_none() {
                case.sysroot.set(true);
            }
            owner.map(|s|Some((case.caller_facts(),s))).ok_or_else(|| {
            format!("cannot resolve the receiver of `{call}`; bind the method to its owning type")
                .into()
        })
        })?;
    let rows = cases.into_iter().filter_map(|(_, p)| p).collect::<Vec<_>>();
    let mut names = rows.iter().map(|(_, s)| s).collect::<Vec<_>>();
    names.sort_unstable();
    names.dedup();
    if let [owner] = names.as_slice() {
        return Ok(format!("{owner}::{suffix}"));
    }
    let mut blocks = Vec::new();
    for owner in names {
        let guard=crate::condition::guard(rows.iter().map(|(facts,s)|(facts, s==owner))).ok_or_else(||format!("`{call}` has no common method path in its targets; bind the method to its owning type"))?;
        blocks.push(format!("#[cfg({guard})] {{ {owner}::{suffix} }}"));
    }
    if blocks.is_empty() {
        return Err("receiver has no active declaration".into());
    }
    Ok(format!("{{ {} }}", blocks.join(" ")))
}

fn trait_binding<'a>(
    defs: &[Location],
    context: &Location,
    path: &ast::Path,
    scopes: impl Iterator<Item = &'a Location>,
    imports: &[(Location, ast::UseTree)],
) -> Option<(Binding, String)> {
    let bindings = symbol::lookup(
        defs,
        context,
        &path_name(path),
        Some(Namespace::Type),
        &mut HashSet::new(),
    );
    let [target] = bindings.as_slice() else {
        return None;
    };
    let name = if target.unresolved.is_none() {
        ast::Trait::cast(target.declaration.node.clone())?
            .name()?
            .to_string()
    } else {
        path.segment()?.name_ref()?.to_string()
    };
    let mut scopes = scopes;
    let binding = scopes
        .find_map(|at| symbol::in_scope_trait(defs, at, target, &name))
        .or_else(|| {
            imports
                .iter()
                .find_map(|(at, tree)| symbol::via_import(defs, at, tree, target, &name))
        })?;
    Some((binding, name))
}
