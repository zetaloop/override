use ra_ap_syntax::{
    AstNode, Edition, ast,
    ast::{HasArgList, HasGenericArgs},
};

use crate::{Result, fragment, source::Location};

use super::ident;

#[derive(Clone)]
pub(crate) struct Target {
    owner: ast::Type,
    pub(crate) trait_: Option<ast::Path>,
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
        )?;
        return Ok(if let Some(t) = i.trait_() {
            format!(
                "<{owner} as {}>::{suffix}",
                super::type_text(source, &site, t.syntax())?
            )
        } else {
            format!("<{owner}>::{suffix}")
        });
    }
    let cases = crate::condition::Case::each(&at.conditions, |case| {
        #[cfg(feature = "build")]
        if !case.discover(source)? {
            return Ok(None);
        }
        let (source, loc) = source.in_case(at, case);
        let owner = crate::expand::CallGraph::for_source(&source, &loc)?
            .and_then(|g| g.qualifier(&loc))
            .ok_or_else(|| {
                case.request_types();
                format!("cannot resolve the receiver of `{call}`; bind its owning type")
            })?;
        Ok(Some((case.caller_facts(), owner)))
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
        let facts = rows.iter().map(|(facts, s)| (facts, s == owner));
        let guard = crate::condition::guard(facts).ok_or_else(|| {
            format!("`{call}` has no common method path across targets; bind its owning type")
        })?;
        blocks.push(format!("#[cfg({guard})] {{ {owner}::{suffix} }}"));
    }
    if blocks.is_empty() {
        return Err("receiver has no active declaration".into());
    }
    Ok(format!("{{ {} }}", blocks.join(" ")))
}
