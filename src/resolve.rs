use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, Edition, SyntaxKind, SyntaxNode, ast,
    ast::{HasGenericArgs, HasGenericParams, HasName},
};

use crate::{
    Result, Source, fragment,
    select::{Parameter, arguments},
    source::Location,
    symbol::{self, Namespace},
};

pub(crate) mod method;
mod parameters;

pub(crate) fn ident(spelling: &str) -> &str {
    spelling.strip_prefix("r#").unwrap_or(spelling)
}

pub(crate) fn symbol(text: &str, edition: Edition) -> Result<String> {
    match fragment::ty(text, edition)? {
        ast::Type::PathType(path) => path
            .path()
            .map(|path| path_text(&path))
            .ok_or_else(|| "missing symbol path".into()),
        _ => Err(format!("expected a symbol path, got `{text}`").into()),
    }
}

pub(crate) fn matches_name(actual: &str, expected: &str) -> bool {
    actual == expected
        || actual
            .strip_suffix(expected)
            .is_some_and(|prefix| prefix.ends_with("::"))
}

pub(crate) fn qualified(location: &Location) -> String {
    let mut names = Vec::new();
    for node in location.ancestors() {
        if let Some(implementation) = ast::Impl::cast(node.clone()) {
            if let Some(ty) = implementation.self_ty() {
                names.push(fragment::spelling(ty.syntax()));
            }
        } else if (ast::Item::can_cast(node.kind())
            || matches!(node.kind(), SyntaxKind::VARIANT | SyntaxKind::RECORD_FIELD))
            && let Some(name) = node.children().find_map(ast::Name::cast)
        {
            names.push(name.text().to_string());
        }
    }
    names.reverse();
    names.join("::")
}

pub(crate) fn is_object(kind: SyntaxKind) -> bool {
    ast::Item::can_cast(kind)
        || ast::Expr::can_cast(kind)
        || matches!(
            kind,
            SyntaxKind::RECORD_FIELD
                | SyntaxKind::TUPLE_FIELD
                | SyntaxKind::RECORD_EXPR_FIELD
                | SyntaxKind::PARAM
                | SyntaxKind::SELF_PARAM
                | SyntaxKind::VARIANT
                | SyntaxKind::MATCH_ARM
        )
}

pub(crate) fn matches_path(path: &ast::Path, expected: &str) -> bool {
    matches_name(&path_text(path), expected) || matches_name(&path_name(path), expected)
}

pub(crate) fn path_text(path: &ast::Path) -> String {
    let parts = path
        .segments()
        .map(|segment| {
            let mut name = if let Some(name) = segment.name_ref() {
                name.text().to_string()
            } else if let Some(ast::PathSegmentKind::Type {
                type_ref,
                trait_ref,
            }) = segment.kind()
            {
                let ty = type_ref
                    .map(|ty| fragment::spelling(ty.syntax()))
                    .unwrap_or_default();
                let trait_ = trait_ref
                    .map(|ty| format!(" as {}", fragment::spelling(ty.syntax())))
                    .unwrap_or_default();
                format!("<{ty}{trait_}>")
            } else {
                String::new()
            };
            if let Some(arguments) = segment
                .syntax()
                .children()
                .find_map(ast::GenericArgList::cast)
            {
                let arguments = arguments
                    .generic_args()
                    .map(|argument| fragment::spelling(argument.syntax()))
                    .collect::<Vec<_>>()
                    .join(",");
                name.push_str(&format!("<{arguments}>"));
            }
            name
        })
        .collect::<Vec<_>>();
    let prefix = if path
        .syntax()
        .first_token()
        .is_some_and(|token| token.kind() == ra_ap_syntax::T![::])
    {
        "::"
    } else {
        ""
    };
    format!("{prefix}{}", parts.join("::"))
}

pub(crate) fn path_name(path: &ast::Path) -> String {
    let mut parts = path
        .qualifier()
        .map(|qualifier| path_name(&qualifier))
        .into_iter()
        .collect::<Vec<_>>();
    if let Some(segment) = path.segment() {
        if let Some(name) = segment.name_ref() {
            parts.push(name.text().to_string());
        } else if segment.type_anchor().is_some() {
            parts.push(path_text(&segment.parent_path()));
        }
    }
    let prefix = if path.qualifier().is_none()
        && path
            .syntax()
            .first_token()
            .is_some_and(|token| token.kind() == ra_ap_syntax::T![::])
    {
        "::"
    } else {
        ""
    };
    format!("{prefix}{}", parts.join("::"))
}

pub(crate) fn call_name(node: &SyntaxNode) -> Option<String> {
    if let Some(call) = ast::MethodCallExpr::cast(node.clone()) {
        return call.name_ref().map(|name| name.text().to_string());
    }
    match ast::CallExpr::cast(node.clone())?.expr()? {
        ast::Expr::PathExpr(path) => path.path().map(|path| path_name(&path)),
        _ => None,
    }
}

pub(crate) fn pattern_names(pattern: &ast::Pat) -> Vec<String> {
    pattern
        .syntax()
        .descendants()
        .filter_map(ast::IdentPat::cast)
        .filter_map(|binding| binding.name())
        .map(|name| name.text().to_string())
        .collect()
}

fn tuple_pattern_bindings(
    fields: impl IntoIterator<Item = ast::Pat>,
    field_count: usize,
) -> Result<Vec<(usize, ast::Pat)>> {
    let fields = fields.into_iter().collect::<Vec<_>>();
    let Some(rest) = fields
        .iter()
        .position(|p| matches!(p, ast::Pat::RestPat(_)))
    else {
        return Ok(fields.into_iter().enumerate().collect());
    };
    let (head, tail) = fields.split_at(rest);
    let tail = &tail[1..];
    let start = field_count
        .checked_sub(tail.len())
        .filter(|s| *s >= head.len())
        .ok_or("described fields overlap across `..`")?;
    Ok(head
        .iter()
        .cloned()
        .enumerate()
        .chain((start..).zip(tail.iter().cloned()))
        .collect())
}

pub(crate) fn node_type(node: &SyntaxNode) -> Option<ast::Type> {
    ast::Type::cast(node.clone())
        .or_else(|| binding_owner(node).children().find_map(ast::Type::cast))
}

pub(crate) fn binding_owner(node: &SyntaxNode) -> SyntaxNode {
    node.parent()
        .filter(|p| {
            ast::Pat::can_cast(node.kind())
                && matches!(p.kind(), SyntaxKind::PARAM | SyntaxKind::LET_STMT)
        })
        .unwrap_or_else(|| node.clone())
}

pub(crate) fn declarations(source: &Source) -> Vec<(String, Location)> {
    source
        .roots()
        .flat_map(|root| root.descendants())
        .map(|location| (location.module.clone(), location))
        .collect()
}

pub(crate) fn types_equal(
    source: &Source,
    at: &Location,
    actual: &ast::Type,
    expected: &ast::Type,
) -> Result<bool> {
    if fragment::spelling(actual.syntax()) == fragment::spelling(expected.syntax()) {
        return Ok(true);
    }
    let range = at.at(actual.syntax().clone()).range();
    let trait_ = ast::Impl::cast(at.node.clone())
        .and_then(|i| i.trait_())
        .as_ref()
        == Some(actual);
    if trait_
        && expected
            .syntax()
            .descendants()
            .any(|n| ast::GenericArgList::can_cast(n.kind()))
        && let Some(imp) = ast::Impl::cast(at.node.clone())
    {
        let block = imp
            .assoc_item_list()
            .and_then(|l| l.l_curly_token())
            .ok_or("impl has no body")?;
        let pos = block.text_range().start();
        let prefix = if imp
            .where_clause()
            .is_some_and(|w| w.syntax().last_token().is_some_and(|t| t.text() == ","))
        {
            " "
        } else if imp.where_clause().is_some() {
            ", "
        } else {
            " where "
        };
        let data = format!("{prefix}Self: {expected} ");
        let mut text = source.to_string();
        text.insert_str(usize::from(pos), &data);
        let mut src = source.clone();
        src.root = fragment::file(&text, src.edition)?;
        let range = ra_ap_syntax::TextRange::at(
            pos + ra_ap_syntax::TextSize::try_from(prefix.len() + 6)?,
            expected.syntax().text_range().len(),
        );
        let q = ra_ap_syntax::algo::find_node_at_range::<ast::PathType>(&src.root, range)
            .ok_or("missing queried trait")?;
        let site = at.at(q.syntax().clone());
        if let Some(w) = &src.world {
            w.sysroot.set(true);
        }
        return crate::expand::CallGraph::for_source(&src, &site)?
            .and_then(|g| {
                for t in [actual.syntax(), q.syntax()] {
                    g.observe_paths(at, t);
                }
                g.scope()
                    .same_bound(at.at(actual.syntax().clone()).range(), range)
            })
            .ok_or_else(|| {
                format!("cannot resolve `{actual}` and `{expected}` in the selected implementation")
                    .into()
            });
    }
    if trait_
        && let (ast::Type::PathType(a), ast::Type::PathType(b)) = (actual, expected)
        && let Some(b) = b
            .path()
            .filter(|p| p.segments().all(|s| s.generic_arg_list().is_none()))
    {
        let compare = || {
            let graph = crate::expand::CallGraph::for_source(source, at)?
                .ok_or("trait scope is unavailable")?;
            for path in [a.path().as_ref(), Some(&b)].into_iter().flatten() {
                graph.observe_paths(at, path.syntax());
            }
            graph
                .scope()
                .implements(range, &b, at.edition)
                .ok_or_else(|| format!("cannot resolve trait `{b}` in the selected scope").into())
        };
        let result = compare();
        if result.is_err()
            && let Some(w) = &source.world
        {
            w.sysroot.set(true);
        }
        return result;
    }
    let mut text = source.to_string();
    let query = format!("({actual}, {expected})");
    text.replace_range(std::ops::Range::<usize>::from(range), &query);
    let mut src = source.clone();
    src.root = fragment::file(&text, src.edition)?;
    let r = ra_ap_syntax::TextRange::at(range.start(), ra_ap_syntax::TextSize::of(query.as_str()));
    let node = src
        .root
        .covering_element(r)
        .ancestors()
        .next()
        .ok_or("missing type query in source context")?;
    let site = at.at(node);
    if let Some(world) = &src.world {
        world.sysroot.set(true);
    }
    let result = crate::expand::CallGraph::for_source(&src, &site)?.and_then(|g| {
        for ty in [actual, expected] {
            g.observe_paths(at, ty.syntax());
        }
        g.scope().equivalent(r)
    });
    result.ok_or_else(|| {
        format!("cannot resolve `{actual}` and `{expected}` in the selected scope").into()
    })
}

pub(crate) fn import_path(tree: &ast::UseTree) -> String {
    let mut parts = tree
        .syntax()
        .ancestors()
        .filter_map(ast::UseTree::cast)
        .filter_map(|tree| tree.path())
        .map(|path| path_name(&path))
        .collect::<Vec<_>>();
    parts.reverse();
    parts.join("::").trim_end_matches("::self").to_owned()
}

fn use_names(tree: &ast::UseTree, prefix: &str, output: &mut Vec<(String, String)>) {
    let path = tree.path().map(|path| path_name(&path)).unwrap_or_default();
    let path = [prefix, &path]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("::");
    if let Some(list) = tree.use_tree_list() {
        for child in list.use_trees() {
            use_names(&child, &path, output);
        }
    } else {
        let path = path.strip_suffix("::self").unwrap_or(&path).to_owned();
        let name = tree
            .rename()
            .and_then(|rename| rename.name())
            .map(|name| name.text().to_string())
            .unwrap_or_else(|| {
                if tree.star_token().is_some() {
                    "*".to_owned()
                } else {
                    path.rsplit("::").next().unwrap_or("").to_owned()
                }
            });
        output.push((name, path));
    }
}

pub(crate) fn imports(location: &Location) -> Vec<(String, String)> {
    let ancestors = location.ancestors();
    let mut output = Vec::new();
    for ancestor in &ancestors {
        for import in ancestor.children().filter_map(ast::Use::cast) {
            if let Some(tree) = import.use_tree() {
                use_names(&tree, "", &mut output);
            }
        }
    }
    output
}

pub(crate) fn module_path(location: &Location) -> String {
    let mut names = location
        .ancestors()
        .into_iter()
        .filter_map(ast::Module::cast)
        .filter_map(|module| module.name())
        .map(|name| name.text().to_string())
        .collect::<Vec<_>>();
    names.reverse();
    if !location.module.is_empty() {
        names.insert(0, location.module.clone());
    }
    names.join("::")
}

pub(crate) fn absolute(name: &str, module: &str) -> String {
    if let Some(name) = name
        .strip_prefix("crate::")
        .or_else(|| name.strip_prefix("::"))
    {
        return name.to_owned();
    }
    let mut parts = module
        .split("::")
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let mut name = name.strip_prefix("self::").unwrap_or(name);
    while let Some(tail) = name.strip_prefix("super::") {
        parts.pop();
        name = tail;
    }
    parts.push(name);
    parts.join("::")
}

pub(crate) fn expected_type(location: &Location) -> Option<ast::Type> {
    let mut node = location.node.clone();
    loop {
        let parent = node.parent()?;
        if let Some(binding) = ast::LetStmt::cast(parent.clone()) {
            return binding.ty();
        }
        if let Some(function) = ast::Fn::cast(parent.clone()) {
            return function.ret_type().and_then(|ret| ret.ty());
        }
        if let Some(closure) = ast::ClosureExpr::cast(parent.clone()) {
            return closure.ret_type().and_then(|ret| ret.ty());
        }
        if let Some(list) = ast::StmtList::cast(parent.clone()) {
            if list.tail_expr().as_ref().map(AstNode::syntax) != Some(&node) {
                return None;
            }
        } else if !matches!(
            parent.kind(),
            SyntaxKind::BLOCK_EXPR | SyntaxKind::PAREN_EXPR
        ) {
            return None;
        }
        node = parent;
    }
}

pub(crate) fn type_text(
    source: &Source,
    context: &Location,
    node: &SyntaxNode,
    substitutions: &[(String, String)],
) -> String {
    let imports = imports(context);
    let definitions = declarations(source)
        .into_iter()
        .map(|(_, at)| at)
        .collect::<Vec<_>>();
    let generics = context
        .ancestors()
        .into_iter()
        .flat_map(|node| node.children().collect::<Vec<_>>())
        .filter_map(ast::GenericParamList::cast)
        .flat_map(|list| list.generic_params().collect::<Vec<_>>())
        .filter_map(|parameter| parameter.syntax().children().find_map(ast::Name::cast))
        .map(|name| name.text().to_owned())
        .collect::<HashSet<_>>();
    let relatives = node
        .descendants()
        .filter_map(ast::Path::cast)
        .filter(|path| {
            path.segments().all(|segment| {
                matches!(
                    segment
                        .name_ref()
                        .map(|name| name.text().to_owned())
                        .as_deref(),
                    Some("self" | "super")
                )
            }) && !path
                .syntax()
                .parent()
                .and_then(ast::Path::cast)
                .is_some_and(|parent| {
                    parent
                        .segment()
                        .and_then(|segment| segment.name_ref())
                        .is_some_and(|name| matches!(name.text(), "self" | "super"))
                })
        })
        .map(|path| {
            let prefix = absolute(&format!("{}::", path_name(&path)), &module_path(context));
            (
                path.syntax().text_range(),
                format!("crate::{prefix}").trim_end_matches("::").to_owned(),
            )
        })
        .collect::<Vec<_>>();
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .map(|token| {
            if let Some((range, text)) = relatives
                .iter()
                .find(|(range, _)| range.contains_range(token.text_range()))
            {
                return if range.start() == token.text_range().start() {
                    text.clone()
                } else {
                    String::new()
                };
            }
            let name = token.text();
            let segment = token
                .parent()
                .and_then(|node| node.parent())
                .and_then(ast::PathSegment::cast);
            let head = segment
                .as_ref()
                .is_some_and(|segment| segment.parent_path().qualifier().is_none());
            let lifetime = token
                .parent()
                .is_some_and(|node| ast::Lifetime::can_cast(node.kind()));
            if (head || lifetime)
                && let Some((_, value)) = substitutions
                    .iter()
                    .find(|(parameter, _)| parameter == name)
            {
                return if head
                    && segment.is_some_and(|segment| {
                        segment
                            .parent_path()
                            .syntax()
                            .parent()
                            .is_some_and(|parent| ast::Path::can_cast(parent.kind()))
                    }) {
                    format!("<{value}>")
                } else {
                    value.clone()
                };
            }
            if !head || generics.contains(name) || name == "Self" {
                return name.to_owned();
            }
            let bindings = symbol::lookup(
                &definitions,
                context,
                name,
                Some(Namespace::Type),
                &mut HashSet::new(),
            );
            if let [b] = bindings.as_slice()
                && b.unresolved.is_none()
            {
                let declaration = &b.declaration;
                if declaration
                    .node
                    .ancestors()
                    .any(|node| ast::StmtList::can_cast(node.kind()))
                {
                    return name.to_owned();
                }
                let full = [declaration.module.clone(), qualified(declaration)]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("::");
                return format!("crate::{full}");
            }
            if let Some((_, target)) = imports.iter().find(|(alias, _)| alias == name) {
                if target.starts_with("self::") || target.starts_with("super::") {
                    return format!("crate::{}", absolute(target, &module_path(context)));
                }
                return target.clone();
            }
            name.to_owned()
        })
        .collect()
}

pub(crate) fn call_declaration(
    source: &Source,
    location: &Location,
    kind: impl Fn(SyntaxKind) -> bool,
) -> Result<Location> {
    if let Some(declaration) = &location.declaration {
        if !kind(declaration.node.kind()) {
            return Err("supplied declaration has the wrong kind".into());
        }
        return Ok(*declaration.clone());
    }
    let g = crate::expand::CallGraph::for_source(source, location)?;
    let decl = resolve_call(source, location, g.as_ref())?;
    if let Some(decl) = decl.filter(|d| kind(d.node.kind())) {
        return Ok(decl);
    }
    if let Some(w) = &source.world {
        w.sysroot.set(true);
    }
    Err(format!(
        "declaration of `{}` is unavailable; supply its declaration",
        location.node
    )
    .into())
}

pub(crate) fn resolve_call(
    source: &Source,
    at: &Location,
    graph: Option<&crate::expand::CallGraph>,
) -> Result<Option<Location>> {
    if let Some(target) = ast::MethodCallExpr::cast(at.node.clone())
        .and_then(|m| m.name_ref())
        .and_then(|n| source.bound(at, n.syntax().text_range()))
    {
        return target.declaration(source, at);
    }
    let d = graph.and_then(|g| g.callable(at));
    if d.is_none() && !at.parents.is_empty() {
        source.call_model(at, None)
    } else {
        Ok(d)
    }
}

fn callable(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::FN | SyntaxKind::STRUCT | SyntaxKind::VARIANT
    )
}

pub(crate) fn argument(
    source: &Source,
    location: &Location,
    parameter: &Parameter,
) -> Result<Option<Location>> {
    let declaration = match parameter {
        Parameter::Name(_) => call_declaration(source, location, callable)?,
        Parameter::Declaration(decl) => {
            let node = &decl.location.node;
            if !matches!(node.kind(), SyntaxKind::PARAM | SyntaxKind::SELF_PARAM) {
                return Err("argument selection requires a parameter declaration".into());
            }
            let owner = node
                .parent()
                .and_then(|list| list.parent())
                .and_then(ast::Fn::cast)
                .ok_or("parameter does not belong to a function")?;
            let owner = decl.location.at(owner.syntax().clone());
            if location
                .declaration
                .as_deref()
                .is_some_and(|f| !f.same(&owner))
            {
                return Err(
                    "parameter belongs to a different function than the supplied call declaration"
                        .into(),
                );
            }
            owner
        }
    };
    let Some(function) = ast::Fn::cast(declaration.node.clone()) else {
        return Ok(None);
    };
    let parameters = function
        .param_list()
        .ok_or("declaration has no parameters")?;
    let method = ast::MethodCallExpr::cast(location.node.clone());
    if method.is_some() && parameters.self_param().is_none() {
        return Err("a method call requires a declaration with a receiver".into());
    }
    if let Some(param) = parameters.self_param()
        && match parameter {
            Parameter::Name(n) => n == "self",
            Parameter::Declaration(d) => d.location.node == *param.syntax(),
        }
    {
        let receiver = method
            .as_ref()
            .and_then(|m| m.receiver())
            .or_else(|| arguments(&location.node)?.args().next())
            .ok_or("call has no receiver")?;
        let mut value = location.at(receiver.syntax().clone());
        if method.is_some()
            && (location.declaration.is_some() || matches!(parameter, Parameter::Declaration(_)))
        {
            value.receiver_of = Some(Box::new(declaration));
        }
        return Ok(Some(value));
    }
    let params = parameters
        .syntax()
        .children()
        .filter(|n| matches!(n.kind(), SyntaxKind::PARAM | SyntaxKind::SELF_PARAM))
        .collect::<Vec<_>>();
    let arguments = method
        .and_then(|m| m.receiver())
        .into_iter()
        .chain(
            arguments(&location.node)
                .ok_or("call has no arguments")?
                .args(),
        )
        .map(|expr| expr.syntax().clone())
        .collect::<Vec<_>>();
    let selected = params
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let matches = match parameter {
                Parameter::Declaration(decl) => *p == decl.location.node,
                Parameter::Name(name) => ast::Param::cast(p.clone())
                    .and_then(|p| p.pat())
                    .is_some_and(|p| binding_name(p, name)),
            };
            matches.then_some(i)
        })
        .collect::<Vec<_>>();
    Ok(parameters::corresponding(
        &params,
        &arguments,
        &selected,
        source,
        &declaration,
        location,
    )?
    .map(|i| location.at(arguments[i].clone())))
}

fn named_fields(location: &Location, list: &SyntaxNode, names: &[String]) -> Vec<Location> {
    list.children()
        .filter(|field| {
            let member = ra_ap_syntax::match_ast! {match field {
                ast::RecordField(f) => f.name().map(|n| n.to_string()),
                ast::RecordExprField(f) => f.field_name().map(|n| n.to_string()),
                ast::RecordPatField(f) => f.field_name().map(|n| n.to_string()),
                _ => None,
            }};
            member.is_some_and(|n| names.iter().any(|wanted| ident(wanted) == ident(&n)))
        })
        .map(|field| location.at(field))
        .collect()
}

pub(crate) fn fields(source: &Source, location: &Location, name: &str) -> Result<Vec<Location>> {
    use ra_ap_syntax::{TextRange, TextSize};
    fragment::name(name, source.edition)?;
    let constructor = matches!(
        location.node.kind(),
        SyntaxKind::CALL_EXPR | SyntaxKind::TUPLE_STRUCT_PAT
    );
    let list = crate::select::field_list(&location.node);
    if !constructor && list.is_none() {
        return Ok(Vec::new());
    }
    let record = list.as_ref().is_some_and(|l| {
        matches!(
            l.kind(),
            SyntaxKind::RECORD_FIELD_LIST
                | SyntaxKind::RECORD_EXPR_FIELD_LIST
                | SyntaxKind::RECORD_PAT_FIELD_LIST
        )
    });
    let layouts = source
        .roots()
        .filter_map(|r| {
            let pat = ast::Pat::cast(r.root.clone())?;
            if !pattern_names(&pat).iter().any(|n| ident(n) == ident(name)) {
                return None;
            }
            let path = match &pat {
                ast::Pat::TupleStructPat(p) if !record => p.path()?,
                ast::Pat::RecordPat(p) if record => p.path()?,
                _ => return None,
            };
            Some((pat, path))
        })
        .collect::<Vec<_>>();
    if record && layouts.is_empty() {
        return Ok(named_fields(
            location,
            list.as_ref().unwrap(),
            &[name.into()],
        ));
    }
    if source.world.is_none() {
        return crate::select::in_cases(source, std::slice::from_ref(location), |s, l| {
            fields(s, l, name)
        });
    }
    let mut model = source.clone();
    let mut ranges = Vec::new();
    if !layouts.is_empty() {
        let mut text = source.to_string();
        text.push_str("\nconst _: () = {");
        for (_, p) in &layouts {
            text.push_str("let _: ");
            let start = TextSize::of(&*text);
            text.push_str(&p.to_string());
            ranges.push(TextRange::new(start, TextSize::of(&*text)));
            text.push(';');
        }
        text.push_str("};");
        model.root = fragment::file(&text, source.edition)?;
    }
    let graph = crate::expand::CallGraph::for_source(&model, location)?;
    let owner = if constructor {
        match &location.declaration {
            Some(d) => *d.clone(),
            None => resolve_call(&model, location, graph.as_ref())?.ok_or_else(|| {
                format!(
                    "declaration of `{}` is unavailable; supply its declaration",
                    location.node
                )
            })?,
        }
    } else {
        location.clone()
    };
    let Some(list) = crate::select::field_list(&owner.node) else {
        return Ok(Vec::new());
    };
    if constructor && !ast::TupleFieldList::can_cast(list.kind()) {
        return Ok(Vec::new());
    }
    let fields = list
        .children()
        .filter(|n| ast::TupleField::can_cast(n.kind()) || ast::Type::can_cast(n.kind()))
        .collect::<Vec<_>>();
    let resolved = graph
        .as_ref()
        .and_then(|g| g.fields(location, (!record).then_some(name), &ranges));
    let (matches, mut positions) = resolved.unwrap_or_else(|| {
        let path = ast::RecordExpr::cast(location.node.clone())
            .and_then(|r| r.path())
            .or_else(|| ast::RecordPat::cast(location.node.clone())?.path());
        let matched = layouts
            .iter()
            .map(|(_, p)| path.as_ref().is_some_and(|r| path_name(r) == path_name(p)))
            .collect();
        (matched, Vec::new())
    });
    let mut names = vec![name.to_owned()];
    for ((pat, _), matched) in layouts.into_iter().zip(matches) {
        if !matched {
            continue;
        }
        match pat {
            ast::Pat::RecordPat(p) => {
                for f in p
                    .record_pat_field_list()
                    .into_iter()
                    .flat_map(|l| l.fields())
                {
                    if f.pat().is_some_and(|p| binding_name(p, name))
                        && let Some(n) = f.name_ref()
                    {
                        names.push(n.to_string());
                    }
                }
            }
            ast::Pat::TupleStructPat(p) => {
                for (i, p) in tuple_pattern_bindings(p.fields(), fields.len())? {
                    if binding_name(p, name) {
                        positions.push(i);
                    }
                }
            }
            _ => {}
        }
    }
    if record {
        return Ok(named_fields(location, &list, &names));
    }
    let members = ast::TupleStructPat::cast(location.node.clone())
        .map(|p| p.fields().map(|n| n.syntax().clone()).collect::<Vec<_>>())
        .or_else(|| {
            arguments(&location.node).map(|l| l.args().map(|e| e.syntax().clone()).collect())
        });
    let mut found = Vec::new();
    for (i, n) in fields
        .iter()
        .enumerate()
        .filter(|(i, _)| positions.contains(i))
    {
        if let Some(m) = &members {
            if let Some(j) = parameters::corresponding(&fields, m, &[i], source, &owner, location)?
            {
                found.push(location.at(m[j].clone()));
            }
        } else {
            found.push(location.at(n.clone()));
        }
    }
    Ok(found)
}

fn binding_name(pattern: ast::Pat, name: &str) -> bool {
    matches!(pattern, ast::Pat::IdentPat(p) if p.pat().is_none() && p.name().is_some_and(|n|ident(n.text())==ident(name)))
}
