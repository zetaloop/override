use std::collections::HashSet;

use ra_ap_syntax::{AstNode, Edition, SyntaxKind, SyntaxNode, ast, ast::HasName};

use crate::{
    Result, Source,
    condition::{Case, has_attribute},
    source::Location,
};

pub(crate) struct Library {
    pub path: String,
    pub import: Option<String>,
}

impl Library {
    pub fn for_source(source: &Source, at: &Location) -> Result<Self> {
        let mut core = true;
        let mut std = true;
        let inspect = source.edition == Edition::Edition2015;
        #[cfg(feature = "build")]
        let inspect = source.input.as_ref().map_or(inspect, |input| {
            input
                .target
                .as_ref()
                .map_or(
                    input.package.data().targets.as_slice(),
                    std::slice::from_ref,
                )
                .iter()
                .any(|t| t.edition == cargo_metadata::Edition::E2015)
        });
        if inspect {
            for (_, (c, s)) in Case::each(&at.conditions, |case| {
                #[cfg(feature = "build")]
                if !case.discover(source)? {
                    return Ok((true, true));
                }
                #[cfg(feature = "build")]
                let root = case
                    .site
                    .as_ref()
                    .map(|site| Location::root(site.files[0].syntax.clone(), site.edition));
                #[cfg(not(feature = "build"))]
                let root = None;
                let Some(mut loc) = root.or_else(|| source.roots().find(|r| r.module.is_empty()))
                else {
                    return Ok((false, false));
                };
                loc.world = Some(case.clone());
                if !loc.available(&at.node) {
                    return Ok((true, true));
                }
                let no_std = has_attribute(&loc, &loc, |m| {
                    m.as_simple_atom().as_deref() == Some("no_std")
                });
                let mut core = loc.edition >= Edition::Edition2018 || no_std;
                let mut std = !no_std;
                for ext in loc.node.children().filter_map(ast::ExternCrate::cast) {
                    let Some(orig) = ext.name_ref() else { continue };
                    let alias = ext
                        .rename()
                        .map(|r| r.name().map(|n| n.to_string()).unwrap_or_default())
                        .unwrap_or_else(|| orig.to_string());
                    match alias.as_str() {
                        "core" if loc.available(ext.syntax()) => core = orig.text() == "core",
                        "std" if loc.available(ext.syntax()) => std = orig.text() == "std",
                        _ => {}
                    }
                }
                Ok((core, std))
            })? {
                core &= c;
                std &= s;
            }
        }
        if core || std {
            return Ok(Self {
                path: if core { "::core" } else { "::std" }.into(),
                import: None,
            });
        }
        let module = module_scope(&at.node)?;
        if let Some(alias) = module
            .children()
            .filter_map(ast::ExternCrate::cast)
            .filter(|e| {
                !e.syntax().children().any(|n| ast::Attr::can_cast(n.kind()))
                    && e.name_ref().is_some_and(|n| n.text() == "core")
            })
            .find_map(|e| e.rename()?.name())
        {
            return Ok(Self {
                path: format!("self::{alias}"),
                import: None,
            });
        }
        let used: HashSet<_> = module
            .descendants_with_tokens()
            .filter_map(|e| e.into_token())
            .filter(|t| t.kind() == SyntaxKind::IDENT)
            .map(|t| crate::resolve::ident(t.text()).to_owned())
            .collect();
        let mut name = "__core".to_owned();
        while used.contains(&name) {
            name.insert(0, '_')
        }
        Ok(Self {
            path: format!("self::{name}"),
            import: Some(name),
        })
    }
}

pub(crate) fn module_scope(node: &SyntaxNode) -> Result<SyntaxNode> {
    node.ancestors()
        .find(|n| matches!(n.kind(), SyntaxKind::SOURCE_FILE | SyntaxKind::ITEM_LIST))
        .ok_or_else(|| "extracted function has no enclosing module".into())
}
