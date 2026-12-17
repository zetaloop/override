use ra_ap_syntax::{
    AstNode, SyntaxKind, SyntaxNode, ast,
    ast::{HasGenericArgs, HasName},
};

use crate::{Result, Selected, Source, flow, fragment, resolve, source::Location};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Namespace {
    Type,
    Value,
    Macro,
}

pub(crate) fn import_target(tree: &ast::UseTree) -> String {
    let path = resolve::import_path(tree);
    if let Some(p) = path.strip_prefix("$crate::") {
        format!("crate::{p}")
    } else {
        path
    }
}

fn name(node: &SyntaxNode) -> Option<String> {
    if let Some(ext) = ast::ExternCrate::cast(node.clone()) {
        return ext
            .rename()
            .and_then(|r| r.name())
            .map(|n| n.text().to_owned())
            .or_else(|| ext.name_ref().map(|n| n.text().to_owned()));
    }
    node.children()
        .find_map(ast::Name::cast)
        .map(|name| name.text().to_owned())
}

fn full(location: &Location) -> String {
    [
        location.krate.clone(),
        location.module.clone(),
        resolve::qualified(location),
    ]
    .into_iter()
    .filter(|part| !part.is_empty())
    .collect::<Vec<_>>()
    .join("::")
}

fn context(location: &Location) -> Location {
    location
        .node
        .children()
        .find(|node| matches!(node.kind(), SyntaxKind::ITEM_LIST | SyntaxKind::STMT_LIST))
        .map_or_else(|| location.clone(), |node| location.at(node))
}

fn self_type(context: &Location) -> Option<(Location, ast::Path)> {
    let mut item = false;
    for node in context.ancestors() {
        let owner = context.at(node.clone());
        if let Some(implementation) = ast::Impl::cast(node.clone()) {
            let ast::Type::PathType(ty) = implementation.self_ty()? else {
                return None;
            };
            return Some((owner, ty.path()?));
        }
        if ast::Adt::can_cast(node.kind()) {
            let mut text = name(&node)?;
            if let Some(parameters) = node.children().find_map(ast::GenericParamList::cast) {
                let arguments = parameters
                    .generic_params()
                    .map(|parameter| {
                        parameter
                            .syntax()
                            .children()
                            .find(|node| {
                                matches!(node.kind(), SyntaxKind::NAME | SyntaxKind::LIFETIME)
                            })
                            .map(|node| node.to_string())
                    })
                    .collect::<Option<Vec<_>>>()?;
                text.push_str(&format!("<{}>", arguments.join(", ")));
            }
            let ast::Type::PathType(ty) = fragment::ty(&text, context.edition).ok()? else {
                return None;
            };
            return Some((owner, ty.path()?));
        }
        if node.kind() == SyntaxKind::TRAIT || item && node.kind() == SyntaxKind::STMT_LIST {
            return None;
        }
        if ast::Item::can_cast(node.kind()) && !ast::MacroCall::can_cast(node.kind()) {
            if item {
                return None;
            }
            item = true;
        }
    }
    None
}

fn same(left: &Location, right: &Location) -> bool {
    left.module == right.module && left.same(right)
}

pub(crate) fn path_namespace(path: &ast::Path) -> Option<Namespace> {
    let parent = path.syntax().parent()?;
    match parent.kind() {
        SyntaxKind::PATH
        | SyntaxKind::PATH_TYPE
        | SyntaxKind::RECORD_EXPR
        | SyntaxKind::RECORD_PAT
        | SyntaxKind::TUPLE_STRUCT_PAT => Some(Namespace::Type),
        SyntaxKind::PATH_EXPR | SyntaxKind::PATH_PAT => Some(Namespace::Value),
        SyntaxKind::MACRO_CALL => Some(Namespace::Macro),
        SyntaxKind::USE_TREE
            if ast::UseTree::cast(parent).is_some_and(|tree| {
                tree.use_tree_list().is_some() || tree.star_token().is_some()
            }) =>
        {
            Some(Namespace::Type)
        }
        _ => None,
    }
}

pub(crate) fn catch_all(source: &Source, site: &Location, p: &ast::Pat) -> Result<bool> {
    match p {
        ast::Pat::WildcardPat(_) => Ok(true),
        ast::Pat::ParenPat(p) => p.pat().map_or(Ok(false), |p| catch_all(source, site, &p)),
        ast::Pat::OrPat(p) => {
            for p in p.pats() {
                if catch_all(source, site, &p)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        ast::Pat::IdentPat(p) => {
            if let Some(pat) = p.pat() {
                return catch_all(source, site, &pat);
            }
            if p.ref_token().is_some() || p.mut_token().is_some() {
                return Ok(true);
            }
            let mut model = source.clone();
            let mut at = site.at(p.syntax().clone());
            if at.file_root() != &source.root {
                let list = ast::MatchExpr::cast(site.node.clone())
                    .and_then(|m| m.match_arm_list())
                    .ok_or("selected object is not a match")?;
                let start = list
                    .l_curly_token()
                    .ok_or("match has no arm list")?
                    .text_range()
                    .end()
                    + site.offset();
                let mut text = source.to_string();
                text.insert_str(usize::from(start), &format!("{p} => (),"));
                model.root = fragment::file(&text, site.edition)?;
                let r = ra_ap_syntax::TextRange::at(start, p.syntax().text_range().len());
                let pat = ra_ap_syntax::algo::find_node_at_range::<ast::IdentPat>(&model.root, r)
                    .ok_or("match binding is unavailable")?;
                at = site.at(pat.syntax().clone());
            }
            let answers = crate::condition::Case::each(&at.conditions, |case| {
                #[cfg(feature = "build")]
                if !case.discover(&model)? {
                    return Ok(None);
                }
                case.request_types();
                let (src, at) = model.in_case(&at, case);
                if !at.available(&at.node) {
                    return Ok(None);
                }
                Ok(crate::expand::CallGraph::for_source(&src, &at)?
                    .and_then(|g| g.pattern_binding(&at)))
            })?;
            Ok(answers.into_iter().any(|(_, v)| v == Some(true)))
        }
        _ => Ok(false),
    }
}

pub(crate) fn statement_macro(node: SyntaxNode) -> Option<ast::MacroCall> {
    if let Some(call) = ast::MacroCall::cast(node.clone()) {
        return Some(call);
    }
    let expr = ast::ExprStmt::cast(node.clone())
        .and_then(|s| s.expr())
        .or_else(|| ast::Expr::cast(node))?;
    if let ast::Expr::MacroExpr(m) = expr {
        m.macro_call()
    } else {
        None
    }
}

pub(crate) fn declaration(source: &Source, scope: &Location) -> Result<Location> {
    let name = scope.symbol.as_deref().ok_or("selection has no symbol")?;
    let at = context(scope);
    let mut candidates = crate::expand::CallGraph::for_source(source, &at)?
        .map(|g| g.symbols(&at, name))
        .unwrap_or_default();
    if let Some(d) = &scope.declaration {
        if candidates.is_empty() {
            return Ok(*d.clone());
        }
        candidates
            .retain(|c| c.same(d) || full(c) == full(d) && fragment::equivalent(&c.node, &d.node));
        if candidates.is_empty() {
            return Err(format!("supplied declaration does not match symbol `{name}`").into());
        }
    }
    match candidates.as_slice() {
        [d] => Ok(d.clone()),
        [] => Err(format!("declaration of `{name}` is unavailable; supply its declaration").into()),
        _ => Err(format!(
            "symbol `{name}` is ambiguous ({}); supply its declaration",
            candidates
                .iter()
                .map(|c| format!("{} {:?}", full(c), c.node.kind()))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .into()),
    }
}

struct Hit {
    at: Location,
    imports: Vec<String>,
}
impl Hit {
    fn path(at: Location) -> Self {
        Self {
            at,
            imports: Vec::new(),
        }
    }
}
fn references(source: &Source, scope: &Location, replacement: &ast::Path) -> Result<Vec<Hit>> {
    let target = scope
        .declaration
        .as_ref()
        .ok_or("symbol has no declaration")?;
    let mut result: Vec<Hit> = Vec::new();
    let method = ast::Fn::cast(target.node.clone())
        .filter(|f| f.param_list().is_some_and(|p| p.self_param().is_some()))
        .and_then(|f| f.name());
    let graph = crate::expand::CallGraph::for_source(source, scope)?;
    let locations = scope.matching(source, |s, node| {
        matches!(
            node.kind(),
            SyntaxKind::USE_TREE
                | SyntaxKind::METHOD_CALL_EXPR
                | SyntaxKind::PATH
                | SyntaxKind::IDENT_PAT
        ) && s.available(node)
    });
    if let Some(g) = &graph {
        for l in &locations {
            if ast::UseTree::cast(l.node.clone())
                .is_some_and(|t| t.use_tree_list().is_none() && t.star_token().is_none())
                && let Some(imports) = g.redirect_import(l, scope, target, replacement)?
            {
                result.push(Hit {
                    at: l.clone(),
                    imports,
                });
            }
        }
    }
    for location in locations {
        if let Some(call) = ast::MethodCallExpr::cast(location.node.clone()) {
            let Some(name) = call.name_ref() else {
                continue;
            };
            if !method
                .as_ref()
                .is_some_and(|m| resolve::ident(m.text()) == resolve::ident(name.text()))
            {
                continue;
            }
            let bound = source.bound(&location, name.syntax().text_range());
            let decl = resolve::resolve_call(source, &location, graph.as_ref())?;
            let matches = if let Some(d) = decl {
                same(&d, target) && d.krate == target.krate
            } else if let (Some(binding), Some(wanted)) = (bound, scope.symbol.as_deref()) {
                binding.path() == wanted
            } else {
                return Err(format!(
                    "cannot resolve `{call}`; supply its declarations or use Source::bind_method"
                )
                .into());
            };
            if !matches {
                continue;
            }
            if replacement.qualifier().is_some() {
                let valid = if let Some(v) = graph
                    .as_ref()
                    .and_then(|g| g.method_target(&location, replacement))
                {
                    v
                } else if let Some(target) = graph
                    .as_ref()
                    .and_then(|g| g.symbol(&location, &resolve::path_name(replacement)))
                {
                    let mut candidate = call.to_string();
                    let range = name.syntax().text_range() - call.syntax().text_range().start();
                    let member = replacement
                        .segment()
                        .and_then(|s| s.name_ref())
                        .ok_or("target has no method name")?;
                    candidate.replace_range(std::ops::Range::<usize>::from(range), member.text());
                    source
                        .call_model(&location, Some(&candidate))?
                        .is_some_and(|d| d.krate == target.krate && same(&d, &target))
                } else {
                    false
                };
                if !valid {
                    return Err(format!(
                        "`{call}` cannot call `{replacement}` by method name; use forward for a qualified function"
                    )
                    .into());
                }
            }
            result.push(Hit::path(location.at(name.syntax().clone())));
            continue;
        }
        if !(ast::Path::cast(location.node.clone()).is_some_and(|p| path_namespace(&p).is_some())
            || ast::IdentPat::can_cast(location.node.kind())
                && matches!(
                    target.node.kind(),
                    SyntaxKind::CONST | SyntaxKind::STRUCT | SyntaxKind::VARIANT
                ))
        {
            continue;
        }
        let semantic = graph
            .as_ref()
            .and_then(|g| g.symbol_reference(&location, target));
        let import = match semantic {
            Some((true, import)) => import,
            None if !location.parents.is_empty()
                && source
                    .model(&location, None, |g, l| g.path_declaration(l))?
                    .is_some_and(|d| same(&d, target) && d.krate == target.krate) =>
            {
                None
            }
            _ => continue,
        };
        if import.is_some_and(|t| {
            result.iter().any(|h| {
                ast::UseTree::can_cast(h.at.node.kind()) && h.at.range() == t.syntax().text_range()
            })
        }) {
            continue;
        }
        let shorthand = location
            .node
            .parent()
            .filter(|parent| ast::PathExpr::can_cast(parent.kind()))
            .and_then(|parent| parent.parent())
            .and_then(ast::RecordExprField::cast)
            .filter(|field| field.colon_token().is_none())
            .map(|field| location.at(field.syntax().clone()));
        let location = shorthand.unwrap_or(location);
        if !result.iter().any(|previous| previous.at.same(&location)) {
            result.push(Hit::path(location));
        }
    }
    Ok(result)
}

mod redirect;
pub(crate) use redirect::redirect;

fn current<'a>(source: &'a mut Source, reference: &Location) -> Result<Selected<'a>> {
    let segments =
        |node: &SyntaxNode| ast::Path::cast(node.clone()).map(|path| path.segments().count());
    let count = segments(&reference.node);
    let location = source
        .find_at(reference.range().start(), |node| {
            node.kind() == reference.node.kind() && segments(node) == count
        })
        .ok_or("symbol reference is missing during redirection")?;
    Ok(Selected {
        source,
        location,
        flow: flow::Options::default(),
        position: None,
    })
}
