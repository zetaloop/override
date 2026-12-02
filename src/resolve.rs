use std::collections::HashSet;

use ra_ap_syntax::{
    AstNode, Edition, SyntaxKind, SyntaxNode, ast,
    ast::{HasGenericArgs, HasName},
};

use crate::{
    Result, Source, fragment,
    select::{Parameter, arguments},
    source::Location,
    symbol::{self, Namespace},
};

mod constant;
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
    context: &Location,
    left: &ast::Type,
    right: &ast::Type,
) -> bool {
    #[derive(Clone, PartialEq)]
    enum Part {
        Name(String),
        Declaration(SyntaxNode),
        Argument(Vec<Part>),
    }
    fn parts(
        defs: &[Location],
        at: &Location,
        node: &SyntaxNode,
        substitutions: &[(String, Vec<Part>)],
        aliases: &mut HashSet<SyntaxNode>,
    ) -> Option<Vec<Part>> {
        if let Some(inner) = ast::ParenType::cast(node.clone()).and_then(|p| p.ty()) {
            return parts(defs, at, inner.syntax(), substitutions, aliases);
        }
        if let Some(path) = ast::Path::cast(node.clone())
            && path.segments().all(|s| {
                s.name_ref().is_some()
                    && s.parenthesized_arg_list().is_none()
                    && s.type_anchor().is_none()
                    && s.return_type_syntax().is_none()
            })
            && path
                .qualifier()
                .is_none_or(|p| p.segments().all(|s| s.generic_arg_list().is_none()))
        {
            let name = path_name(&path);
            let args = path.segment()?.generic_arg_list();
            if args.is_none()
                && let Some((_, value)) = substitutions.iter().find(|(p, _)| p == &name)
            {
                return Some(value.clone());
            }
            let ns = if path
                .syntax()
                .parent()
                .is_some_and(|n| ast::PathExpr::can_cast(n.kind()))
            {
                Namespace::Value
            } else {
                Namespace::Type
            };
            let bindings = symbol::lookup(defs, at, &name, Some(ns), &mut HashSet::new());
            let mut result = match bindings.as_slice() {
                [b] if b.unresolved.is_none() => {
                    let declaration = &b.declaration.node;
                    let body =
                        ast::TypeAlias::cast(declaration.clone()).and_then(|alias| alias.ty());
                    let generics = declaration.children().find_map(ast::GenericParamList::cast);
                    if body.is_some() || generics.is_some() {
                        let mut actual = args
                            .iter()
                            .flat_map(|l| l.generic_args())
                            .map(|arg| {
                                Some((
                                    arg.clone(),
                                    parts(defs, at, arg.syntax(), substitutions, aliases)?,
                                ))
                            })
                            .collect::<Option<Vec<_>>>()?
                            .into_iter()
                            .peekable();
                        let mut params = Vec::new();
                        for p in generics.into_iter().flat_map(|l| l.generic_params()) {
                            let key = p
                                .syntax()
                                .children()
                                .find(|n| {
                                    matches!(n.kind(), SyntaxKind::NAME | SyntaxKind::LIFETIME)
                                })?
                                .to_string();
                            let value = if matches!(p, ast::GenericParam::LifetimeParam(_))
                                && !matches!(
                                    actual.peek(),
                                    Some((ast::GenericArg::LifetimeArg(_), _))
                                ) {
                                vec![Part::Name("'_".into())]
                            } else if let Some((_, value)) = actual.next_if(|(arg, _)| {
                                !matches!(arg, ast::GenericArg::AssocTypeArg(_))
                            }) {
                                value
                            } else {
                                let default = match p {
                                    ast::GenericParam::TypeParam(t) => {
                                        t.default_type()?.syntax().clone()
                                    }
                                    ast::GenericParam::ConstParam(c) => {
                                        c.default_val()?.syntax().clone()
                                    }
                                    _ => return None,
                                };
                                if !aliases.insert(default.clone()) {
                                    return None;
                                }
                                let value =
                                    parts(defs, &b.declaration, &default, &params, aliases)?;
                                aliases.remove(&default);
                                value
                            };
                            params.push((key, value));
                        }
                        if let Some(body) = body {
                            if actual.next().is_some() || !aliases.insert(declaration.clone()) {
                                return None;
                            }
                            let value =
                                parts(defs, &b.declaration, body.syntax(), &params, aliases);
                            aliases.remove(declaration);
                            return value;
                        }
                        let mut result = vec![Part::Declaration(declaration.clone())];
                        result.extend(params.into_iter().map(|(_, v)| Part::Argument(v)));
                        for (arg, v) in actual {
                            if !matches!(arg, ast::GenericArg::AssocTypeArg(_)) {
                                return None;
                            }
                            result.push(Part::Argument(v));
                        }
                        return Some(result);
                    }
                    vec![Part::Declaration(b.declaration.node.clone())]
                }
                [b] if b.imports.is_empty() && path.qualifier().is_none() => vec![Part::Name(name)],
                [b] => vec![Part::Name(b.unresolved.clone()?)],
                [] => vec![Part::Name(name)],
                _ => return None,
            };
            if let Some(args) = args {
                result.extend(parts(defs, at, args.syntax(), substitutions, aliases)?);
            }
            return Some(result);
        }
        if ast::Lifetime::can_cast(node.kind())
            && let Some((_, value)) = substitutions.iter().find(|(p, _)| p == &node.to_string())
        {
            return Some(value.clone());
        }
        let mut result = Vec::new();
        for element in node.children_with_tokens() {
            match element {
                ra_ap_syntax::NodeOrToken::Node(n) => {
                    result.extend(parts(defs, at, &n, substitutions, aliases)?)
                }
                ra_ap_syntax::NodeOrToken::Token(t) if !t.kind().is_trivia() => {
                    result.push(Part::Name(t.text().to_owned()))
                }
                _ => {}
            }
        }
        Some(result)
    }
    let defs = declarations(source)
        .into_iter()
        .map(|(_, at)| at)
        .collect::<Vec<_>>();
    let resolve = |ty: &ast::Type| parts(&defs, context, ty.syntax(), &[], &mut HashSet::new());
    resolve(left).is_some_and(|left| Some(left) == resolve(right))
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

fn imports(location: &Location) -> Vec<(String, String)> {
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

fn paths(location: &Location, name: &str) -> Vec<String> {
    let mut current = name.to_owned();
    let aliases = imports(location);
    let mut seen = HashSet::new();
    while seen.insert(current.clone()) {
        let head = current.split("::").next().unwrap_or("");
        let Some((_, target)) = aliases.iter().find(|(alias, _)| alias == head) else {
            break;
        };
        current = format!("{target}{}", &current[head.len()..]);
    }
    let module = module_path(location);
    let mut paths = vec![absolute(&current, &module)];
    if !current.contains("::") {
        paths.extend(
            aliases
                .iter()
                .filter(|(alias, _)| alias == "*")
                .map(|(_, prefix)| absolute(&format!("{prefix}::{current}"), &module)),
        );
    }
    paths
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

#[derive(Clone)]
enum GenericBinding {
    Type(ScopedType),
    Const(constant::Argument),
    Lifetime(String),
}

type Bindings = std::rc::Rc<[(String, GenericBinding)]>;

struct Destination<'a> {
    site: &'a Location,
    library: &'a str,
}
impl std::ops::Deref for Destination<'_> {
    type Target = Location;
    fn deref(&self) -> &Location {
        self.site
    }
}

#[derive(Clone)]
pub(crate) struct ScopedType {
    pub site: Location,
    pub ty: ast::Type,
    env: Bindings,
}

impl ScopedType {
    pub fn new(site: &Location, ty: ast::Type) -> Self {
        Self {
            site: site.clone(),
            ty,
            env: std::rc::Rc::from([]),
        }
    }

    pub fn child(&self, ty: ast::Type) -> Self {
        Self {
            site: self.site.clone(),
            ty,
            env: std::rc::Rc::clone(&self.env),
        }
    }

    pub fn resolve(defs: &[Location], input: &Self) -> Self {
        let mut cur = input.clone();
        let mut aliases = Vec::<Location>::new();
        while let ast::Type::PathType(ref path_ty) = cur.ty {
            let Some(path) = path_ty.path() else {
                break;
            };
            let name = path_name(&path);
            let args = path.segment().and_then(|s| s.generic_arg_list());
            if args.is_none()
                && let Some((_, GenericBinding::Type(bound))) =
                    cur.env.iter().find(|(k, _)| k == &name)
            {
                // An argument resumes the expansion in which it was written.
                aliases.truncate(
                    aliases
                        .iter()
                        .rposition(|a| a == &bound.site)
                        .map_or(0, |i| i + 1),
                );
                cur = bound.clone();
                continue;
            }
            let bindings = symbol::lookup(
                defs,
                &cur.site,
                &name,
                Some(Namespace::Type),
                &mut HashSet::new(),
            );
            let [b] = bindings.as_slice() else {
                break;
            };
            if b.unresolved.is_some() {
                break;
            }
            let Some(alias) = ast::TypeAlias::cast(b.declaration.node.clone()) else {
                break;
            };
            if aliases.contains(&b.declaration) {
                break;
            }
            aliases.push(b.declaration.clone());
            let Some(target) = alias.ty() else {
                break;
            };
            let Some(next_env) = bind_generics(&cur, &b.declaration, path_ty) else {
                break;
            };
            cur = Self {
                site: b.declaration.clone(),
                ty: target,
                env: next_env,
            };
        }
        cur
    }

    #[cfg(feature = "expand")]
    pub fn to_ast(&self, defs: &[Location], target: &Location) -> Option<ast::Type> {
        self.write_type(defs, target, "::core")
    }

    pub(crate) fn write_type(
        &self,
        defs: &[Location],
        target: &Location,
        library: &str,
    ) -> Option<ast::Type> {
        fragment::ty(
            &self.render(
                defs,
                &Destination {
                    site: target,
                    library,
                },
            )?,
            target.edition,
        )
        .ok()
    }

    fn render(&self, defs: &[Location], target: &Destination) -> Option<String> {
        self.render_inner(defs, target, &mut Vec::new())
    }

    fn render_inner(
        &self,
        defs: &[Location],
        target: &Destination,
        seen_aliases: &mut Vec<Location>,
    ) -> Option<String> {
        self.render_node(defs, target, self.ty.syntax(), seen_aliases)
    }

    fn render_node(
        &self,
        defs: &[Location],
        target: &Destination,
        node: &SyntaxNode,
        seen_aliases: &mut Vec<Location>,
    ) -> Option<String> {
        if let Some(lt) = ast::Lifetime::cast(node.clone()) {
            let raw = lt.text();
            return Some(match self.env.iter().find(|(k, _)| k == raw) {
                Some((_, GenericBinding::Lifetime(s))) => s.clone(),
                _ => raw.to_owned(),
            });
        }
        if let Some(ca) = ast::ConstArg::cast(node.clone()) {
            let expr = ca.expr()?;
            let arg = constant::Argument::new(&self.site, expr.syntax().clone(), self.env.clone());
            return if node
                .parent()
                .is_some_and(|p| ast::ArrayType::can_cast(p.kind()))
            {
                arg.render_expr(defs, target)
            } else {
                arg.render_const_arg(defs, target)
            };
        }
        if let Some(path) = ast::Path::cast(node.clone())
            && path.qualifier().is_none()
            && path
                .segment()
                .is_some_and(|s| s.generic_arg_list().is_none() && s.type_anchor().is_none())
            && node.parent().is_some_and(|p| ast::Path::can_cast(p.kind()))
            && let Some((_, GenericBinding::Type(ty))) =
                self.env.iter().find(|(k, _)| k == &path_name(&path))
        {
            return Some(format!(
                "<{}>",
                ty.render_inner(defs, target, seen_aliases)?
            ));
        }
        if let Some(pt) = ast::PathType::cast(node.clone()) {
            let path = pt.path()?;
            let mut root = path.clone();
            while let Some(q) = root.qualifier() {
                root = q;
            }
            let root_in_env = root
                .segment()
                .is_some_and(|s| s.generic_arg_list().is_none() && s.type_anchor().is_none())
                && self.env.iter().any(|(k, _)| k == &path_name(&root));
            let simple_segments = path.segments().all(|s| s.type_anchor().is_none())
                && path
                    .qualifier()
                    .is_none_or(|q| q.segments().all(|s| s.generic_arg_list().is_none()));
            if path.qualifier().is_none()
                && path
                    .segment()
                    .is_some_and(|s| s.generic_arg_list().is_none() && s.type_anchor().is_none())
                && let Some((_, binding)) = self.env.iter().find(|(k, _)| k == &path_name(&path))
            {
                return match binding {
                    GenericBinding::Type(ty) => ty.render_inner(defs, target, seen_aliases),
                    GenericBinding::Lifetime(s) => Some(s.clone()),
                    GenericBinding::Const(arg) => arg.render(defs, target, path.segment().as_ref()),
                };
            }
            if !root_in_env && simple_segments {
                let bare = path_name(&path);
                let type_hits = symbol::lookup(
                    defs,
                    &self.site,
                    &bare,
                    Some(Namespace::Type),
                    &mut HashSet::new(),
                );
                if node
                    .parent()
                    .is_some_and(|p| ast::TypeArg::can_cast(p.kind()))
                    && path.segment().and_then(|s| s.generic_arg_list()).is_none()
                    && !matches!(type_hits.as_slice(), [tb] if tb.unresolved.is_none())
                {
                    let val_hits = symbol::lookup(
                        defs,
                        &self.site,
                        &bare,
                        Some(Namespace::Value),
                        &mut HashSet::new(),
                    );
                    if matches!(
                        val_hits.as_slice(),
                        [vb] if vb.unresolved.is_none()
                            && matches!(
                                vb.declaration.node.kind(),
                                SyntaxKind::CONST | SyntaxKind::CONST_PARAM
                            )
                    ) {
                        return constant::Argument::new(
                            &self.site,
                            path.syntax().clone(),
                            self.env.clone(),
                        )
                        .render(defs, target, path.segment().as_ref());
                    }
                }
                if bare == "Self" {
                    return Some(path.to_string());
                }
                if let [b] = type_hits.as_slice() {
                    let decl = &b.declaration;
                    let same = symbol::lookup(
                        defs,
                        target,
                        &bare,
                        Some(Namespace::Type),
                        &mut HashSet::new(),
                    );
                    let keep_rel = (!bare.starts_with("self::") && !bare.starts_with("super::"))
                        || module_path(&self.site) == module_path(target);
                    let keep_head = keep_rel
                        && matches!(
                            same.as_slice(),
                            [found] if found.same_target(b)
                                && (!bare.contains("::")
                                    || b.unresolved.is_some()
                                    || !found.imports.is_empty()
                                    || constant::accessible(decl, target))
                        )
                        || b.unresolved.is_none() && ast::TypeParam::can_cast(decl.node.kind());
                    if !keep_head
                        && b.unresolved.is_none()
                        && let Some(alias) = ast::TypeAlias::cast(decl.node.clone())
                        && !constant::accessible(decl, target)
                    {
                        if seen_aliases.contains(decl) {
                            return None;
                        }
                        let next = Self {
                            site: decl.clone(),
                            ty: alias.ty()?,
                            env: bind_generics(self, decl, &pt)?,
                        };
                        seen_aliases.push(decl.clone());
                        let out = next.render_inner(defs, target, seen_aliases);
                        seen_aliases.pop();
                        return out;
                    }
                    let head = if keep_head {
                        bare
                    } else if let Some(external) = &b.unresolved {
                        if b.imports.is_empty()
                            && path.as_single_name_ref().is_some()
                            && matches!(
                                same.as_slice(),
                                [other] if other.unresolved.is_some() && other.imports.is_empty()
                            )
                        {
                            bare
                        } else if !b.imports.is_empty() || bare.starts_with("::") {
                            format!("::{}", external.trim_start_matches("::"))
                        } else if bare.starts_with("self::") || bare.starts_with("super::") {
                            format!("crate::{}", absolute(&bare, &module_path(&self.site)))
                        } else {
                            bare
                        }
                    } else if constant::accessible(decl, target) {
                        let full = [decl.module.clone(), qualified(decl)]
                            .into_iter()
                            .filter(|p| !p.is_empty())
                            .collect::<Vec<_>>()
                            .join("::");
                        format!("crate::{full}")
                    } else {
                        return None;
                    };
                    return Some(
                        if let Some(args) = path.segment().and_then(|s| s.generic_arg_list()) {
                            format!(
                                "{head}{}",
                                self.render_node(defs, target, args.syntax(), seen_aliases)?
                            )
                        } else {
                            head
                        },
                    );
                }
            }
        }
        node.children_with_tokens()
            .map(|child| match child {
                ra_ap_syntax::NodeOrToken::Token(t) => Some(t.text().to_owned()),
                ra_ap_syntax::NodeOrToken::Node(n) => {
                    self.render_node(defs, target, &n, seen_aliases)
                }
            })
            .collect()
    }
}

pub(crate) fn scoped_value_type(
    source: &Source,
    defs: &[Location],
    location: &Location,
    expression: &ast::Expr,
) -> Option<ScopedType> {
    match expression {
        ast::Expr::RefExpr(reference) => {
            let inner_expr = reference.expr()?;
            let inner = scoped_value_type(
                source,
                defs,
                &location.at(inner_expr.syntax().clone()),
                &inner_expr,
            )?;
            let ty = fragment::ty(
                &format!(
                    "&{}{}",
                    if reference.mut_token().is_some() {
                        "mut "
                    } else {
                        ""
                    },
                    inner.ty
                ),
                inner.site.edition,
            )
            .ok()?;
            Some(inner.child(ty))
        }
        ast::Expr::ParenExpr(paren) => {
            let inner = paren.expr()?;
            scoped_value_type(source, defs, &location.at(inner.syntax().clone()), &inner)
        }
        ast::Expr::CastExpr(cast) => Some(ScopedType::new(
            &location.at(expression.syntax().clone()),
            cast.ty()?,
        )),
        ast::Expr::PathExpr(path) => {
            let name = path_name(&path.path()?);
            if name == "self" {
                let imp = location.ancestors().into_iter().find_map(ast::Impl::cast)?;
                return Some(ScopedType::new(
                    &location.at(imp.syntax().clone()),
                    imp.self_ty()?,
                ));
            }
            if let Some((binding, _)) = symbol::locals(
                &location.at(expression.syntax().clone()),
                &name,
                Some(Namespace::Value),
            ) {
                let parent = binding.node.parent()?;
                if let Some(parameter) = ast::Param::cast(parent.clone()) {
                    return Some(ScopedType::new(&binding, parameter.ty()?));
                }
                let declaration = ast::LetStmt::cast(parent)?;
                if let Some(ty) = declaration.ty() {
                    return Some(ScopedType::new(&binding, ty));
                }
                let initializer = declaration.initializer()?;
                return scoped_value_type(
                    source,
                    defs,
                    &binding.at(initializer.syntax().clone()),
                    &initializer,
                );
            }
            let declaration = call_declaration(
                source,
                &location.at(expression.syntax().clone()),
                ast::Fn::can_cast,
            )
            .ok()?;
            let ty = ast::Fn::cast(declaration.node.clone())?.ret_type()?.ty()?;
            Some(ScopedType::new(&declaration, ty))
        }
        ast::Expr::BlockExpr(block) if block.modifier().is_none() => {
            let tail = block.stmt_list()?.tail_expr()?;
            scoped_value_type(source, defs, &location.at(tail.syntax().clone()), &tail)
        }
        ast::Expr::PrefixExpr(prefix) if prefix.op_kind() == Some(ast::UnaryOp::Deref) => {
            let inner = prefix.expr()?;
            deref_type(
                defs,
                &scoped_value_type(source, defs, &location.at(inner.syntax().clone()), &inner)?,
            )
        }
        ast::Expr::FieldExpr(field) => {
            let base = field.expr()?;
            field_type(
                defs,
                &scoped_value_type(source, defs, &location.at(base.syntax().clone()), &base)?,
                field.name_ref()?.text(),
            )
        }
        ast::Expr::IndexExpr(index) => {
            let base = index.base()?;
            index_type(
                defs,
                &scoped_value_type(source, defs, &location.at(base.syntax().clone()), &base)?,
            )
        }
        _ => {
            let declaration = call_declaration(
                source,
                &location.at(expression.syntax().clone()),
                ast::Fn::can_cast,
            )
            .ok()?;
            let ty = ast::Fn::cast(declaration.node.clone())?.ret_type()?.ty()?;
            Some(ScopedType::new(&declaration, ty))
        }
    }
}

pub(crate) fn retarget_type(
    source: &Source,
    site: &Location,
    target: &Location,
    ty: ast::Type,
    library: &str,
) -> Option<ast::Type> {
    let defs = declarations(source)
        .into_iter()
        .map(|(_, at)| at)
        .collect::<Vec<_>>();
    let origin = if ty.syntax().ancestors().last().as_ref() == Some(&site.root) {
        site.at(ty.syntax().clone())
    } else {
        site.clone()
    };
    ScopedType::new(&origin, ty).write_type(&defs, target, library)
}

#[cfg(feature = "expand")]
pub(crate) fn inferred_type(
    text: &str,
    expr: &ast::Expr,
    at: &Location,
    target: &Location,
    defs: &[Location],
    library: &str,
) -> Option<String> {
    fn render(
        ty: &ast::Type,
        expr: &ast::Expr,
        at: &Location,
        target: &Destination<'_>,
        defs: &[Location],
    ) -> Option<String> {
        if !ty.syntax().descendants().any(|n| {
            matches!(
                n.kind(),
                SyntaxKind::INFER_TYPE | SyntaxKind::UNDERSCORE_EXPR
            )
        }) {
            return Some(ty.to_string());
        }
        let (ast::Type::ArrayType(array), ast::Expr::ArrayExpr(values)) = (ty, expr) else {
            return None;
        };
        let (element, length) = match values.kind() {
            ast::ArrayExprKind::Repeat {
                initializer,
                repeat,
            } => {
                let n = repeat?;
                let length = constant::Argument::new(
                    &at.at(n.syntax().clone()),
                    n.syntax().clone(),
                    Default::default(),
                )
                .render_expr(defs, target)?;
                (initializer, length)
            }
            ast::ArrayExprKind::ElementList(elements) => {
                let mut elements = elements.filter(|e| at.available(e.syntax()));
                let first = elements.next();
                let length = elements.count() + usize::from(first.is_some());
                (first, length.to_string())
            }
        };
        let element_ty = array.ty()?;
        let element = match element {
            Some(e) => render(&element_ty, &e, at, target, defs)?,
            None if !element_ty
                .syntax()
                .descendants()
                .any(|n| ast::InferType::can_cast(n.kind())) =>
            {
                element_ty.to_string()
            }
            None => return None,
        };
        Some(format!("[{element}; {length}]"))
    }
    render(
        &fragment::ty(text, target.edition).ok()?,
        expr,
        at,
        &Destination {
            site: target,
            library,
        },
        defs,
    )
}

pub(crate) fn value_type(
    source: &Source,
    location: &Location,
    target: &Location,
    expression: &ast::Expr,
    library: &str,
) -> Option<ast::Type> {
    let defs = declarations(source)
        .into_iter()
        .map(|(_, at)| at)
        .collect::<Vec<_>>();
    scoped_value_type(source, &defs, location, expression)?.write_type(&defs, target, library)
}

fn bind_generics(
    caller: &ScopedType,
    declaration: &Location,
    path_ty: &ast::PathType,
) -> Option<Bindings> {
    let args = path_ty.path()?.segment()?.generic_arg_list();
    let Some(generics) = declaration
        .node
        .children()
        .find_map(ast::GenericParamList::cast)
    else {
        return args
            .is_none_or(|l| {
                l.generic_args()
                    .all(|a| matches!(a, ast::GenericArg::LifetimeArg(_)))
            })
            .then(|| std::rc::Rc::from([]));
    };
    let mut actual = args.into_iter().flat_map(|l| l.generic_args()).peekable();
    let mut env = Vec::<(String, GenericBinding)>::new();
    for param in generics.generic_params() {
        let name = param
            .syntax()
            .children()
            .find(|n| matches!(n.kind(), SyntaxKind::NAME | SyntaxKind::LIFETIME))?
            .to_string();
        match param {
            ast::GenericParam::LifetimeParam(_) => {
                let text = if let Some(ast::GenericArg::LifetimeArg(la)) =
                    actual.next_if(|a| matches!(a, ast::GenericArg::LifetimeArg(_)))
                {
                    let raw = la
                        .lifetime()
                        .map_or_else(|| "'_".to_owned(), |lt| lt.to_string());
                    match caller.env.iter().find(|(k, _)| k == &raw) {
                        Some((_, GenericBinding::Lifetime(s))) => s.clone(),
                        _ => raw,
                    }
                } else {
                    "'_".to_owned()
                };
                env.push((name, GenericBinding::Lifetime(text)));
            }
            ast::GenericParam::TypeParam(tp) => {
                let bound = if let Some(arg) = actual.next_if(|a| {
                    !matches!(
                        a,
                        ast::GenericArg::AssocTypeArg(_) | ast::GenericArg::LifetimeArg(_)
                    )
                }) {
                    let ast::GenericArg::TypeArg(ta) = arg else {
                        return None;
                    };
                    caller.child(ta.ty()?)
                } else {
                    ScopedType {
                        site: declaration.clone(),
                        ty: tp.default_type()?,
                        env: std::rc::Rc::from(env.as_slice()),
                    }
                };
                env.push((name, GenericBinding::Type(bound)));
            }
            ast::GenericParam::ConstParam(cp) => {
                let arg = if let Some(arg) = actual.next_if(|a| {
                    !matches!(
                        a,
                        ast::GenericArg::AssocTypeArg(_) | ast::GenericArg::LifetimeArg(_)
                    )
                }) {
                    let node = match arg {
                        ast::GenericArg::ConstArg(arg) => arg.expr()?.syntax().clone(),
                        ast::GenericArg::TypeArg(arg) => {
                            let ast::Type::PathType(ty) = arg.ty()? else {
                                return None;
                            };
                            ty.path()?.syntax().clone()
                        }
                        _ => return None,
                    };
                    constant::Argument::new(&caller.site, node, caller.env.clone())
                } else {
                    constant::Argument::new(
                        declaration,
                        cp.default_val()?.expr()?.syntax().clone(),
                        env.as_slice().into(),
                    )
                };
                env.push((name, GenericBinding::Const(arg)));
            }
        }
    }
    if actual.any(|arg| !matches!(arg, ast::GenericArg::AssocTypeArg(_))) {
        return None;
    }
    Some(std::rc::Rc::from(env))
}

pub(crate) fn deref_type(defs: &[Location], ty: &ScopedType) -> Option<ScopedType> {
    let cur = ScopedType::resolve(defs, ty);
    match &cur.ty {
        ast::Type::ParenType(paren) => deref_type(defs, &cur.child(paren.ty()?)),
        ast::Type::RefType(reference) => Some(cur.child(reference.ty()?)),
        ast::Type::PtrType(pointer) => Some(cur.child(pointer.ty()?)),
        _ => None,
    }
}

pub(crate) fn field_type(defs: &[Location], ty: &ScopedType, field: &str) -> Option<ScopedType> {
    let cur = ScopedType::resolve(defs, ty);
    match &cur.ty {
        ast::Type::ParenType(paren) => field_type(defs, &cur.child(paren.ty()?), field),
        ast::Type::RefType(reference) => field_type(defs, &cur.child(reference.ty()?), field),
        ast::Type::TupleType(tuple) => Some(cur.child(tuple.fields().nth(field.parse().ok()?)?)),
        ast::Type::PathType(path_ty) => {
            let path = path_ty.path()?;
            let bindings = symbol::lookup(
                defs,
                &cur.site,
                &path_name(&path),
                Some(Namespace::Type),
                &mut HashSet::new(),
            );
            let [b] = bindings.as_slice() else {
                return None;
            };
            if b.unresolved.is_some() {
                return None;
            }
            let owner = &b.declaration;
            let list = crate::select::field_list(&owner.node)?;
            let declared = if ast::RecordFieldList::can_cast(list.kind()) {
                list.children()
                    .filter_map(ast::RecordField::cast)
                    .find(|candidate| {
                        candidate
                            .name()
                            .is_some_and(|name| ident(name.text()) == ident(field))
                    })?
                    .ty()?
            } else if ast::TupleFieldList::can_cast(list.kind()) {
                list.children()
                    .filter_map(ast::TupleField::cast)
                    .nth(field.parse().ok()?)?
                    .ty()?
            } else {
                return None;
            };
            let child_env = bind_generics(&cur, owner, path_ty).unwrap_or_default();
            if owner
                .node
                .children()
                .filter_map(ast::GenericParamList::cast)
                .flat_map(|l| l.type_or_const_params())
                .filter_map(|p| p.syntax().children().find_map(ast::Name::cast))
                .any(|param| {
                    !child_env.iter().any(|(k, _)| k == param.text())
                        && declared
                            .syntax()
                            .descendants_with_tokens()
                            .filter_map(|e| e.into_token())
                            .any(|tok| tok.text() == param.text())
                })
            {
                return None;
            }
            Some(ScopedType {
                site: owner.clone(),
                ty: declared,
                env: child_env,
            })
        }
        _ => None,
    }
}

pub(crate) fn index_type(defs: &[Location], ty: &ScopedType) -> Option<ScopedType> {
    let cur = ScopedType::resolve(defs, ty);
    match &cur.ty {
        ast::Type::ParenType(paren) => index_type(defs, &cur.child(paren.ty()?)),
        ast::Type::RefType(reference) => index_type(defs, &cur.child(reference.ty()?)),
        ast::Type::ArrayType(array) => Some(cur.child(array.ty()?)),
        ast::Type::SliceType(slice) => Some(cur.child(slice.ty()?)),
        _ => None,
    }
}

pub(crate) fn type_shape(
    source: &Source,
    location: &Location,
    ty: &ast::Type,
) -> Result<(String, Vec<String>)> {
    let mut context = location.clone();
    let mut ty = ty.clone();
    let mut seen = HashSet::new();
    loop {
        let ast::Type::PathType(path_type) = &ty else {
            return Err(format!("expected a return container, got `{ty}`").into());
        };
        let path = path_type.path().ok_or("type has no path")?;
        let name = path_name(&path);
        let arguments = path
            .segment()
            .and_then(|segment| segment.generic_arg_list())
            .map(|arguments| {
                arguments
                    .generic_args()
                    .map(|argument| type_text(source, &context, argument.syntax(), &[]))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !seen.insert((module_path(&context), ty.to_string())) {
            return Err("cyclic return type alias".into());
        }
        if context
            .ancestors()
            .iter()
            .flat_map(|node| node.children())
            .filter_map(ast::GenericParamList::cast)
            .flat_map(|list| list.generic_params())
            .any(|parameter| {
                parameter
                    .syntax()
                    .children()
                    .find_map(ast::Name::cast)
                    .is_some_and(|parameter| parameter.text() == name)
            })
        {
            return Err(format!("return container `{name}` is a generic parameter").into());
        }
        let candidates = nominal_types(source, &context, &ty.to_string());
        if let Some(declaration) = candidates.first() {
            let Some(alias) = ast::TypeAlias::cast(declaration.node.clone()) else {
                return Ok((qualified(declaration), arguments));
            };
            let parameters = alias
                .syntax()
                .children()
                .find_map(ast::GenericParamList::cast)
                .map(|list| list.generic_params().collect::<Vec<_>>())
                .unwrap_or_default();
            if arguments.len() > parameters.len() {
                return Err("type alias has too many arguments".into());
            }
            let mut substitutions = Vec::new();
            for (index, parameter) in parameters.iter().enumerate() {
                let name = parameter
                    .syntax()
                    .children()
                    .find(|node| matches!(node.kind(), SyntaxKind::NAME | SyntaxKind::LIFETIME))
                    .ok_or("type alias parameter has no name")?
                    .to_string();
                let argument = arguments
                    .get(index)
                    .cloned()
                    .or_else(|| match parameter {
                        ast::GenericParam::TypeParam(parameter) => parameter
                            .default_type()
                            .map(|ty| type_text(source, declaration, ty.syntax(), &substitutions)),
                        _ => None,
                    })
                    .ok_or_else(|| format!("type alias parameter `{name}` requires an argument"))?;
                substitutions.push((name, argument));
            }
            let body = alias.ty().ok_or("type alias has no body")?;
            let text = type_text(source, declaration, body.syntax(), &substitutions);
            ty = fragment::ty(&text, location.edition)?;
            context = declaration.clone();
            continue;
        }
        let mut resolved = name.clone();
        for (alias, target) in imports(&context) {
            if resolved == alias
                || resolved
                    .strip_prefix(&alias)
                    .is_some_and(|suffix| suffix.starts_with("::"))
            {
                resolved = format!("{target}{}", &resolved[alias.len()..]);
                break;
            }
        }
        let resolved = resolved.trim_start_matches("::");
        let canonical = match resolved {
            "Result" => "core::result::Result",
            "Option" => "core::option::Option",
            name => name,
        };
        return Ok((canonical.to_owned(), arguments));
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
    let mut reference = location.clone();
    let mut name = call_name(&location.node)
        .or_else(|| {
            ast::TupleStructPat::cast(location.node.clone())?
                .path()
                .map(|p| path_name(&p))
        })
        .ok_or("selection requires a named call or constructor")?;
    let definitions = declarations(source)
        .into_iter()
        .map(|(_, at)| at)
        .collect::<Vec<_>>();
    if let Some(call) = ast::MethodCallExpr::cast(location.node.clone()) {
        let member = call.name_ref().ok_or("method call has no name")?;
        return method::resolve(
            &definitions,
            location,
            std::iter::empty(),
            &call,
            member.text(),
            source.bound(location, member.syntax().text_range()),
        )?
        .and_then(|method| method.declaration)
        .filter(|decl| kind(decl.node.kind()))
        .ok_or_else(|| {
            format!("declaration of `{call}` is unavailable; supply its signature").into()
        });
    }
    let wanted = {
        let mut visited = HashSet::new();
        'reference: loop {
            if !visited.insert((reference.node.clone(), name.clone())) {
                return Err("cyclic callable binding".into());
            }
            let head = name.split("::").next().ok_or("empty callable name")?;
            let namespace = if name == head {
                Namespace::Value
            } else {
                Namespace::Type
            };
            let local = symbol::locals(&reference, head, Some(namespace));
            for ancestor in reference.ancestors() {
                if let Some((binding, owner)) = &local
                    && *owner == ancestor
                {
                    if namespace == Namespace::Type {
                        return Err(format!(
                            "`{name}` depends on a generic type; supply its declaration"
                        )
                        .into());
                    }
                    let parent = binding.node.parent();
                    if let Some(declaration) = parent.clone().and_then(ast::LetStmt::cast)
                        && let Some(ast::Expr::PathExpr(path)) = declaration.initializer()
                        && let Some(path) = path.path()
                    {
                        name = path_name(&path);
                        reference = binding.at(path.syntax().clone());
                        continue 'reference;
                    }
                    let description =
                        if parent.is_some_and(|node| ast::Param::can_cast(node.kind())) {
                            "a callable parameter"
                        } else {
                            "a local callable value"
                        };
                    return Err(format!("`{name}` is {description}; supply its declaration").into());
                }
                if ancestor.kind() == SyntaxKind::STMT_LIST {
                    let local = ancestor.children().find(|node| {
                        let namespace = name == head
                            || matches!(
                                node.kind(),
                                SyntaxKind::MODULE
                                    | SyntaxKind::STRUCT
                                    | SyntaxKind::ENUM
                                    | SyntaxKind::UNION
                                    | SyntaxKind::TRAIT
                                    | SyntaxKind::TYPE_ALIAS
                            );
                        namespace
                            && ast::Item::can_cast(node.kind())
                            && node
                                .children()
                                .find_map(ast::Name::cast)
                                .is_some_and(|item| item.text() == head)
                    });
                    if let Some(local) = local {
                        let declaration = reference.at(local);
                        if name == head {
                            if kind(declaration.node.kind()) {
                                return Ok(declaration);
                            }
                            return Err(format!(
                                "`{name}` names a different kind of local declaration"
                            )
                            .into());
                        }
                        let owner = [declaration.module.clone(), qualified(&declaration)]
                            .into_iter()
                            .filter(|part| !part.is_empty())
                            .collect::<Vec<_>>()
                            .join("::");
                        break 'reference vec![format!("{owner}{}", &name[head.len()..])];
                    }
                }
            }
            break paths(&reference, &name);
        }
    };
    let candidates = definitions
        .into_iter()
        .filter_map(|declaration| {
            if !kind(declaration.node.kind()) {
                return None;
            }
            let full = [declaration.module.clone(), qualified(&declaration)]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("::");
            wanted
                .iter()
                .any(|wanted| full == *wanted || full.strip_prefix("crate::") == Some(wanted))
                .then_some(declaration)
        })
        .collect::<Vec<_>>();
    match candidates.as_slice() {
        [declaration] => Ok(declaration.clone()),
        [] => Err(format!("declaration of `{name}` is unavailable; supply its declaration").into()),
        _ => Err(format!("declaration of `{name}` is ambiguous; specify its impl or trait").into()),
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

fn nominal_types(source: &Source, usage: &Location, text: &str) -> Vec<Location> {
    let mut usage = usage.clone();
    let mut text = text.to_owned();
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    loop {
        let Ok(mut ty) = fragment::ty(&text, usage.edition) else {
            break;
        };
        while let ast::Type::RefType(reference) = &ty {
            let Some(inner) = reference.ty() else { break };
            ty = inner;
        }
        let ast::Type::PathType(ty) = ty else { break };
        let Some(path) = ty.path() else { break };
        let name = path_name(&path);
        if !seen.insert((module_path(&usage), name.clone())) {
            break;
        }
        let Some(head) = name.split("::").next() else {
            break;
        };
        if usage
            .ancestors()
            .iter()
            .flat_map(|node| node.children())
            .filter_map(ast::GenericParamList::cast)
            .flat_map(|list| list.generic_params())
            .any(|parameter| {
                parameter
                    .syntax()
                    .children()
                    .find_map(ast::Name::cast)
                    .is_some_and(|parameter| parameter.text() == head)
            })
        {
            break;
        }
        let kind = |kind| {
            matches!(
                kind,
                SyntaxKind::STRUCT
                    | SyntaxKind::ENUM
                    | SyntaxKind::VARIANT
                    | SyntaxKind::UNION
                    | SyntaxKind::TRAIT
                    | SyntaxKind::TYPE_ALIAS
            )
        };
        let local = usage
            .ancestors()
            .into_iter()
            .filter_map(ast::StmtList::cast)
            .find_map(|scope| {
                scope.syntax().children().find(|node| {
                    (kind(node.kind()) || node.kind() == SyntaxKind::MODULE)
                        && node
                            .children()
                            .find_map(ast::Name::cast)
                            .is_some_and(|name| name.text() == head)
                })
            });
        let candidates = if let Some(local) = local {
            let local = usage.at(local);
            if name == head {
                vec![local]
            } else {
                let wanted = format!("{}{}", qualified(&local), &name[head.len()..]);
                local
                    .descendants()
                    .into_iter()
                    .filter(|candidate| {
                        kind(candidate.node.kind()) && qualified(candidate) == wanted
                    })
                    .collect()
            }
        } else {
            let paths = paths(&usage, &name);
            declarations(source)
                .into_iter()
                .filter_map(|(module, candidate)| {
                    let full = [module, qualified(&candidate)]
                        .into_iter()
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join("::");
                    (kind(candidate.node.kind()) && paths.contains(&full)).then_some(candidate)
                })
                .collect::<Vec<_>>()
        };
        let [candidate] = candidates.as_slice() else {
            break;
        };
        result.push(candidate.clone());
        let Some(alias) = ast::TypeAlias::cast(candidate.node.clone()) else {
            break;
        };
        let Some(ty) = alias.ty() else { break };
        text = fragment::spelling(ty.syntax());
        usage = candidate.clone();
    }
    result
}

#[cfg(feature = "expand")]
pub(crate) type GlobExclusion<'a> = &'a dyn Fn(&Location, &str, Namespace, &[ast::UseTree]) -> bool;

#[cfg(feature = "expand")]
fn builtin_path(
    defs: &[Location],
    site: &Location,
    namespace: Namespace,
    name: &str,
    excludes_globs: GlobExclusion<'_>,
) -> Option<String> {
    let bindings = symbol::lookup(defs, site, name, Some(namespace), &mut HashSet::new());
    let path = match bindings.as_slice() {
        [] if !name.contains("::") => name,
        [b] if b.unresolved.is_some() && b.imports.is_empty() && !name.contains("::") => name,
        [b] if name.contains("::") || b.unresolved_glob().is_none() => b.unresolved.as_deref()?,
        _ if !name.contains("::") => {
            let globs = bindings
                .iter()
                .map(symbol::Binding::unresolved_glob)
                .collect::<Option<Vec<_>>>()?;
            let non_stdlib: Vec<_> = globs
                .into_iter()
                .filter(|g| {
                    let target = symbol::import_target(g);
                    let root = target
                        .trim_start_matches("::")
                        .split("::")
                        .next()
                        .unwrap_or("");
                    !matches!(root, "core" | "std" | "alloc")
                })
                .collect();
            if non_stdlib.is_empty() || excludes_globs(site, name, namespace, &non_stdlib) {
                name
            } else if let [b] = bindings.as_slice() {
                b.unresolved.as_deref()?
            } else {
                return None;
            }
        }
        _ => return None,
    };
    Some(path.trim_start_matches("::").replace("r#", ""))
}

#[cfg(feature = "expand")]
fn primitive_path(
    defs: &[Location],
    site: &Location,
    path: &ast::Path,
    excludes_globs: GlobExclusion<'_>,
) -> bool {
    use hir_def::builtin_type::BuiltinType;
    path.segment().and_then(|s| s.generic_arg_list()).is_none()
        && builtin_path(
            defs,
            site,
            Namespace::Type,
            &path_name(path),
            excludes_globs,
        )
        .is_some_and(|raw| {
            let name = raw
                .strip_prefix("core::primitive::")
                .or_else(|| raw.strip_prefix("std::primitive::"))
                .unwrap_or(&raw);
            BuiltinType::by_name(&hir_expand::name::Name::new_root(name))
                .is_some_and(|ty| ty != BuiltinType::Str)
        })
}

#[cfg(feature = "expand")]
fn direct_marker(
    defs: &[Location],
    site: &Location,
    path: &ast::Path,
    excludes_globs: GlobExclusion<'_>,
) -> Option<&'static str> {
    if path.segment().and_then(|s| s.generic_arg_list()).is_some() {
        return None;
    }
    match builtin_path(
        defs,
        site,
        Namespace::Type,
        &path_name(path),
        excludes_globs,
    )?
    .as_str()
    {
        "Copy" | "core::marker::Copy" | "std::marker::Copy" => Some("Copy"),
        "Clone" | "core::clone::Clone" | "std::clone::Clone" => Some("Clone"),
        "Sized" | "core::marker::Sized" | "std::marker::Sized" => Some("Sized"),
        _ => None,
    }
}

#[cfg(feature = "expand")]
fn implies_copy_bound(
    defs: &[Location],
    site: &Location,
    path: &ast::Path,
    excludes_globs: GlobExclusion<'_>,
    seen: &mut Vec<Location>,
) -> bool {
    use ra_ap_syntax::ast::HasTypeBounds;
    if direct_marker(defs, site, path, excludes_globs) == Some("Copy") {
        return true;
    }
    let bindings = symbol::lookup(
        defs,
        site,
        &path_name(path),
        Some(Namespace::Type),
        &mut HashSet::new(),
    );
    let [b] = bindings.as_slice() else {
        return false;
    };
    if b.unresolved.is_some() || seen.iter().any(|d| d.same(&b.declaration)) {
        return false;
    }
    let Some(tr) = ast::Trait::cast(b.declaration.node.clone()) else {
        return false;
    };
    seen.push(b.declaration.clone());
    tr.type_bound_list().is_some_and(|list| {
        list.bounds().any(|bound| {
            bound.question_mark_token().is_none()
                && bound
                    .ty()
                    .and_then(|ty| match ty {
                        ast::Type::PathType(pt) => pt.path(),
                        _ => None,
                    })
                    .is_some_and(|p| {
                        implies_copy_bound(defs, &b.declaration, &p, excludes_globs, seen)
                    })
        })
    })
}

#[cfg(feature = "expand")]
fn type_param_is_copy(
    defs: &[Location],
    site: &Location,
    param_decl: &Location,
    excludes_globs: GlobExclusion<'_>,
) -> bool {
    use ra_ap_syntax::ast::HasTypeBounds;
    let check_bounds = |at: &Location, list: Option<ast::TypeBoundList>| {
        list.is_some_and(|l| {
            l.bounds().any(|bound| {
                bound.question_mark_token().is_none()
                    && bound
                        .ty()
                        .and_then(|ty| match ty {
                            ast::Type::PathType(pt) => pt.path(),
                            _ => None,
                        })
                        .is_some_and(|p| {
                            implies_copy_bound(defs, at, &p, excludes_globs, &mut Vec::new())
                        })
            })
        })
    };
    if ast::TypeParam::cast(param_decl.node.clone())
        .is_some_and(|tp| check_bounds(param_decl, tp.type_bound_list()))
    {
        return true;
    }
    for base in [site, param_decl] {
        for anc in base.ancestors() {
            let anc_loc = base.at(anc.clone());
            for wc in anc.children().filter_map(ast::WhereClause::cast) {
                for pred in wc.predicates() {
                    let Some(ast::Type::PathType(pt)) = pred.ty() else {
                        continue;
                    };
                    let Some(path) = pt.path() else {
                        continue;
                    };
                    if path.segment().and_then(|s| s.generic_arg_list()).is_some() {
                        continue;
                    }
                    let hits = symbol::lookup(
                        defs,
                        &anc_loc,
                        &path_name(&path),
                        Some(Namespace::Type),
                        &mut HashSet::new(),
                    );
                    if let [b] = hits.as_slice()
                        && b.unresolved.is_none()
                        && b.declaration.same(param_decl)
                        && check_bounds(&anc_loc, pred.type_bound_list())
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

#[cfg(feature = "expand")]
fn same_resolved_type(
    defs: &[Location],
    left: &ScopedType,
    right: &ScopedType,
    excludes_globs: GlobExclusion<'_>,
) -> bool {
    let l = ScopedType::resolve(defs, left);
    let r = ScopedType::resolve(defs, right);
    match (&l.ty, &r.ty) {
        (ast::Type::ParenType(a), _) => a
            .ty()
            .is_some_and(|ia| same_resolved_type(defs, &l.child(ia), &r, excludes_globs)),
        (_, ast::Type::ParenType(b)) => b
            .ty()
            .is_some_and(|ib| same_resolved_type(defs, &l, &r.child(ib), excludes_globs)),
        (ast::Type::RefType(a), ast::Type::RefType(b)) => {
            a.mut_token().is_some() == b.mut_token().is_some()
                && a.ty().zip(b.ty()).is_some_and(|(ia, ib)| {
                    same_resolved_type(defs, &l.child(ia), &r.child(ib), excludes_globs)
                })
        }
        (ast::Type::PtrType(a), ast::Type::PtrType(b)) => {
            a.mut_token().is_some() == b.mut_token().is_some()
                && a.ty().zip(b.ty()).is_some_and(|(ia, ib)| {
                    same_resolved_type(defs, &l.child(ia), &r.child(ib), excludes_globs)
                })
        }
        (ast::Type::TupleType(a), ast::Type::TupleType(b)) => {
            a.fields().count() == b.fields().count()
                && a.fields().zip(b.fields()).all(|(fa, fb)| {
                    same_resolved_type(defs, &l.child(fa), &r.child(fb), excludes_globs)
                })
        }
        (ast::Type::PathType(pa), ast::Type::PathType(pb)) => {
            let (Some(path_a), Some(path_b)) = (pa.path(), pb.path()) else {
                return false;
            };
            let ba = symbol::lookup(
                defs,
                &l.site,
                &path_name(&path_a),
                Some(Namespace::Type),
                &mut HashSet::new(),
            );
            let bb = symbol::lookup(
                defs,
                &r.site,
                &path_name(&path_b),
                Some(Namespace::Type),
                &mut HashSet::new(),
            );
            match (ba.as_slice(), bb.as_slice()) {
                ([da], [db]) if da.unresolved.is_none() && db.unresolved.is_none() => {
                    da.declaration.same(&db.declaration)
                        && bind_generics(&l, &da.declaration, pa)
                            .zip(bind_generics(&r, &db.declaration, pb))
                            .is_some_and(|(sa, sb)| {
                                sa.len() == sb.len()
                                    && sa.iter().zip(sb.iter()).all(|((_, va), (_, vb))| {
                                        match (va, vb) {
                                            (
                                                GenericBinding::Type(ta),
                                                GenericBinding::Type(tb),
                                            ) => same_resolved_type(defs, ta, tb, excludes_globs),
                                            (
                                                GenericBinding::Const(a),
                                                GenericBinding::Const(b),
                                            ) => a.same(defs, b),
                                            (
                                                GenericBinding::Lifetime(_),
                                                GenericBinding::Lifetime(_),
                                            ) => true,
                                            _ => false,
                                        }
                                    })
                            })
                }
                _ => {
                    path_a
                        .segment()
                        .and_then(|s| s.generic_arg_list())
                        .is_none()
                        && path_b
                            .segment()
                            .and_then(|s| s.generic_arg_list())
                            .is_none()
                        && primitive_path(defs, &l.site, &path_a, excludes_globs)
                        && primitive_path(defs, &r.site, &path_b, excludes_globs)
                        && path_a
                            .segment()
                            .and_then(|s| s.name_ref())
                            .map(|n| n.text().to_owned())
                            == path_b
                                .segment()
                                .and_then(|s| s.name_ref())
                                .map(|n| n.text().to_owned())
                }
            }
        }
        _ => false,
    }
}

#[cfg(feature = "expand")]
fn active_at(site: &Location, loc: &Location) -> bool {
    let default_case;
    let case = match &site.world {
        Some(w) => w.as_ref(),
        None => {
            default_case = crate::condition::Case::default();
            &default_case
        }
    };
    loc.ancestors()
        .iter()
        .all(|anc| case.active(&loc.krate, anc))
}

#[cfg(feature = "expand")]
fn has_derive_copy(
    defs: &[Location],
    site: &Location,
    decl: &Location,
    excludes_globs: GlobExclusion<'_>,
) -> bool {
    let standard = |path: &str, item: &str, module: &str| {
        builtin_path(defs, decl, Namespace::Macro, path, excludes_globs).is_some_and(|path| {
            if path == item {
                return true;
            }
            let Some(path) = path
                .strip_prefix("core::")
                .or_else(|| path.strip_prefix("std::"))
            else {
                return false;
            };
            let (parent, member) = path.rsplit_once("::").unwrap_or(("", path));
            member == item && (parent == module || parent.starts_with("prelude::"))
        })
    };
    crate::condition::has_attribute(site, decl, |meta| {
        let ast::Meta::TokenTreeMeta(call) = meta else {
            return false;
        };
        let (Some(path), Some(tt)) = (call.path(), call.token_tree()) else {
            return false;
        };
        standard(&path_name(&path), "derive", "")
            && fragment::spelling(tt.syntax())
                .strip_prefix('(')
                .and_then(|s| s.strip_suffix(')'))
                .is_some_and(|paths| {
                    paths
                        .split(',')
                        .filter(|p| !p.is_empty())
                        .any(|p| standard(p, "Copy", "marker"))
                })
    })
}

#[cfg(feature = "expand")]
type CopyMemo = std::collections::HashMap<(SyntaxNode, usize), (Bindings, bool)>;

#[cfg(feature = "expand")]
fn explicit_copy_impl(
    defs: &[Location],
    use_site: &Location,
    target_decl: &Location,
    subs: &[(String, GenericBinding)],
    excludes_globs: GlobExclusion<'_>,
    memo: &mut CopyMemo,
) -> bool {
    use ra_ap_syntax::ast::HasTypeBounds;
    'imp: for imp_loc in defs.iter().filter(|d| d.node.kind() == SyntaxKind::IMPL) {
        let Some(imp) = ast::Impl::cast(imp_loc.node.clone()) else {
            continue;
        };
        if imp.excl_token().is_some() {
            continue;
        }
        let Some(ast::Type::PathType(trait_pt)) = imp.trait_() else {
            continue;
        };
        let Some(trait_path) = trait_pt.path() else {
            continue;
        };
        if direct_marker(defs, imp_loc, &trait_path, excludes_globs) != Some("Copy") {
            continue;
        }
        let Some(ast::Type::PathType(self_pt)) = imp.self_ty() else {
            continue;
        };
        let Some(self_path) = self_pt.path() else {
            continue;
        };
        let self_hits = symbol::lookup(
            defs,
            imp_loc,
            &path_name(&self_path),
            Some(Namespace::Type),
            &mut HashSet::new(),
        );
        let [sb] = self_hits.as_slice() else {
            continue;
        };
        if sb.unresolved.is_some()
            || !sb.declaration.same(target_decl)
            || !active_at(use_site, imp_loc)
        {
            continue;
        }
        let mut imp_params = Vec::<(String, bool)>::new();
        let mut imp_lifetimes = HashSet::<String>::new();
        if let Some(generics) = imp
            .syntax()
            .children()
            .find_map(ast::GenericParamList::cast)
        {
            for param in generics.generic_params() {
                match param {
                    ast::GenericParam::LifetimeParam(lp) => {
                        if lp.type_bound_list().is_some() {
                            continue 'imp;
                        }
                        if let Some(lt) = lp.lifetime() {
                            imp_lifetimes.insert(lt.to_string());
                        }
                    }
                    ast::GenericParam::ConstParam(_) => {}
                    ast::GenericParam::TypeParam(tp) => {
                        let Some(name) = tp.name() else {
                            continue 'imp;
                        };
                        let mut needs_copy = false;
                        if let Some(bounds) = tp.type_bound_list() {
                            for b in bounds.bounds() {
                                let Some(ast::Type::PathType(bpt)) = b.ty() else {
                                    continue 'imp;
                                };
                                let Some(bpath) = bpt.path() else {
                                    continue 'imp;
                                };
                                let marker = direct_marker(defs, imp_loc, &bpath, excludes_globs);
                                if b.question_mark_token().is_some() {
                                    if marker != Some("Sized") {
                                        continue 'imp;
                                    }
                                } else {
                                    match marker {
                                        Some("Copy" | "Clone") => needs_copy = true,
                                        Some("Sized") => {}
                                        _ => continue 'imp,
                                    }
                                }
                            }
                        }
                        imp_params.push((name.text().to_owned(), needs_copy));
                    }
                }
            }
        }
        if let Some(wc) = imp.syntax().children().find_map(ast::WhereClause::cast) {
            for pred in wc.predicates() {
                let Some(ast::Type::PathType(ppt)) = pred.ty() else {
                    continue 'imp;
                };
                let Some(ppath) = ppt.path() else {
                    continue 'imp;
                };
                if ppath.segment().and_then(|s| s.generic_arg_list()).is_some() {
                    continue 'imp;
                }
                let pname = path_name(&ppath);
                let Some(entry) = imp_params.iter_mut().find(|(n, _)| n == &pname) else {
                    continue 'imp;
                };
                if let Some(bounds) = pred.type_bound_list() {
                    for b in bounds.bounds() {
                        let Some(ast::Type::PathType(bpt)) = b.ty() else {
                            continue 'imp;
                        };
                        let Some(bpath) = bpt.path() else {
                            continue 'imp;
                        };
                        let marker = direct_marker(defs, imp_loc, &bpath, excludes_globs);
                        if b.question_mark_token().is_some() {
                            if marker != Some("Sized") {
                                continue 'imp;
                            }
                        } else {
                            match marker {
                                Some("Copy" | "Clone") => entry.1 = true,
                                Some("Sized") => {}
                                _ => continue 'imp,
                            }
                        }
                    }
                }
            }
        }
        let Some(imp_subs) = bind_generics(
            &ScopedType::new(imp_loc, ast::Type::PathType(self_pt.clone())),
            target_decl,
            &self_pt,
        ) else {
            continue;
        };
        if imp_subs.len() != subs.len() {
            continue;
        }
        let mut matched_params = Vec::<(String, ScopedType)>::new();
        let mut matched_consts = Vec::<(Location, &constant::Argument)>::new();
        for ((_, self_arg), (_, actual_arg)) in imp_subs.iter().zip(subs.iter()) {
            match (self_arg, actual_arg) {
                (GenericBinding::Type(self_ty), GenericBinding::Type(actual_ty)) => {
                    if let ast::Type::PathType(spt) = &self_ty.ty
                        && let Some(spath) = spt.path()
                        && spath.segment().and_then(|s| s.generic_arg_list()).is_none()
                        && let sname = path_name(&spath)
                        && let Some((_, needs_copy)) = imp_params.iter().find(|(n, _)| n == &sname)
                    {
                        if let Some((_, prev)) = matched_params.iter().find(|(n, _)| n == &sname) {
                            if !same_resolved_type(defs, prev, actual_ty, excludes_globs) {
                                continue 'imp;
                            }
                        } else {
                            if *needs_copy && !copy_type_memo(defs, actual_ty, excludes_globs, memo)
                            {
                                continue 'imp;
                            }
                            matched_params.push((sname, actual_ty.clone()));
                        }
                        continue;
                    }
                    if !same_resolved_type(defs, self_ty, actual_ty, excludes_globs) {
                        continue 'imp;
                    }
                }
                (GenericBinding::Lifetime(lt), GenericBinding::Lifetime(actual)) => {
                    if lt != "'_" && lt != actual && !imp_lifetimes.contains(lt) {
                        continue 'imp;
                    }
                }
                (GenericBinding::Const(arg), GenericBinding::Const(actual)) => {
                    if let Some(param) = arg.parameter(defs).filter(|p| imp_loc.contains(p)) {
                        if let Some((_, prev)) = matched_consts.iter().find(|(p, _)| p == &param) {
                            if !prev.same(defs, actual) {
                                continue 'imp;
                            }
                        } else {
                            matched_consts.push((param, actual));
                        }
                    } else if !arg.same(defs, actual) {
                        continue 'imp;
                    }
                }
                _ => continue 'imp,
            }
        }
        if imp_params
            .iter()
            .any(|(n, needs)| *needs && !matched_params.iter().any(|(m, _)| m == n))
        {
            continue;
        }
        return true;
    }
    false
}

#[cfg(feature = "expand")]
pub(crate) fn copy_type(
    defs: &[Location],
    input: &ScopedType,
    excludes_globs: GlobExclusion<'_>,
) -> bool {
    copy_type_memo(
        defs,
        input,
        excludes_globs,
        &mut std::collections::HashMap::new(),
    )
}

#[cfg(feature = "expand")]
fn copy_type_memo(
    defs: &[Location],
    input: &ScopedType,
    excludes_globs: GlobExclusion<'_>,
    memo: &mut CopyMemo,
) -> bool {
    let cur = ScopedType::resolve(defs, input);
    let key = (
        cur.ty.syntax().clone(),
        std::rc::Rc::as_ptr(&cur.env).cast::<()>() as usize,
    );
    if let Some((_, cached)) = memo.get(&key) {
        return *cached;
    }
    let result = match &cur.ty {
        ast::Type::RefType(r) => r.mut_token().is_none(),
        ast::Type::PtrType(_) | ast::Type::FnPtrType(_) | ast::Type::NeverType(_) => true,
        ast::Type::ParenType(p) => p
            .ty()
            .is_some_and(|t| copy_type_memo(defs, &cur.child(t), excludes_globs, memo)),
        ast::Type::TupleType(p) => p
            .fields()
            .all(|t| copy_type_memo(defs, &cur.child(t), excludes_globs, memo)),
        ast::Type::ArrayType(p) => p
            .ty()
            .is_some_and(|t| copy_type_memo(defs, &cur.child(t), excludes_globs, memo)),
        ast::Type::PathType(path_ty) => {
            let Some(path) = path_ty.path() else {
                return false;
            };
            if primitive_path(defs, &cur.site, &path, excludes_globs) {
                true
            } else {
                let name = path_name(&path);
                let bindings = symbol::lookup(
                    defs,
                    &cur.site,
                    &name,
                    Some(Namespace::Type),
                    &mut HashSet::new(),
                );
                match bindings.as_slice() {
                    [b] if b.unresolved.is_none() => {
                        let d = &b.declaration;
                        if d.node.kind() == SyntaxKind::TYPE_PARAM {
                            path.segment().and_then(|s| s.generic_arg_list()).is_none()
                                && type_param_is_copy(defs, &cur.site, d, excludes_globs)
                        } else if !matches!(
                            d.node.kind(),
                            SyntaxKind::STRUCT | SyntaxKind::ENUM | SyntaxKind::UNION
                        ) {
                            false
                        } else if let Some(subs) = bind_generics(&cur, d, path_ty) {
                            let derived = has_derive_copy(defs, &cur.site, d, excludes_globs)
                                && subs.iter().all(|(_, b)| match b {
                                    GenericBinding::Type(arg_scoped) => {
                                        copy_type_memo(defs, arg_scoped, excludes_globs, memo)
                                    }
                                    GenericBinding::Const(_) | GenericBinding::Lifetime(_) => true,
                                });
                            derived
                                || explicit_copy_impl(
                                    defs,
                                    &cur.site,
                                    d,
                                    &subs,
                                    excludes_globs,
                                    memo,
                                )
                        } else {
                            false
                        }
                    }
                    _ => builtin_path(defs, &cur.site, Namespace::Type, &name, excludes_globs)
                        .is_some_and(|raw| {
                            matches!(
                                raw.as_str(),
                                "PhantomData"
                                    | "core::marker::PhantomData"
                                    | "std::marker::PhantomData"
                            )
                        }),
                }
            }
        }
        _ => false,
    };
    memo.insert(key, (std::rc::Rc::clone(&cur.env), result));
    result
}

#[cfg(feature = "expand")]
pub(crate) fn lifetime_free_type(
    defs: &[Location],
    input: &ScopedType,
    excludes_globs: GlobExclusion<'_>,
) -> bool {
    let cur = ScopedType::resolve(defs, input);
    match &cur.ty {
        ast::Type::RefType(_) => false,
        ast::Type::NeverType(_) => true,
        ast::Type::PtrType(_) | ast::Type::FnPtrType(_) => {
            cur.ty
                .syntax()
                .descendants_with_tokens()
                .all(|e| e.kind() != SyntaxKind::LIFETIME)
                && cur.env.iter().all(|(name, bound)| {
                    !cur.ty
                        .syntax()
                        .descendants_with_tokens()
                        .filter_map(|e| e.into_token())
                        .any(|tok| tok.text() == name)
                        || match bound {
                            GenericBinding::Type(st) => {
                                lifetime_free_type(defs, st, excludes_globs)
                            }
                            GenericBinding::Const(_) => true,
                            GenericBinding::Lifetime(s) => s == "'static",
                        }
                })
        }
        ast::Type::ParenType(p) => p
            .ty()
            .is_some_and(|t| lifetime_free_type(defs, &cur.child(t), excludes_globs)),
        ast::Type::TupleType(p) => p
            .fields()
            .all(|t| lifetime_free_type(defs, &cur.child(t), excludes_globs)),
        ast::Type::ArrayType(p) => p
            .ty()
            .is_some_and(|t| lifetime_free_type(defs, &cur.child(t), excludes_globs)),
        ast::Type::PathType(path_ty) => path_ty
            .path()
            .is_some_and(|path| primitive_path(defs, &cur.site, &path, excludes_globs)),
        _ => false,
    }
}

fn references_type(source: &Source, usage: &Location, name: &str, target: &Location) -> bool {
    let references = nominal_types(source, usage, name);
    if let Some(record) =
        ast::RecordExpr::cast(target.node.clone()).and_then(|record| record.path())
    {
        let record = path_name(&record);
        let targets = nominal_types(source, target, &record);
        if references.is_empty() && targets.is_empty() {
            let target_paths = paths(target, &record);
            return paths(usage, name)
                .iter()
                .any(|path| target_paths.contains(path));
        }
        references
            .iter()
            .any(|reference| targets.iter().any(|target| reference.same(target)))
    } else {
        references.iter().any(|reference| reference.same(target))
    }
}

pub(crate) fn fields(source: &Source, location: &Location, name: &str) -> Result<Vec<Location>> {
    fragment::name(name, source.edition)?;
    let constructor = matches!(
        location.node.kind(),
        SyntaxKind::CALL_EXPR | SyntaxKind::TUPLE_STRUCT_PAT
    );
    let owner = if constructor {
        &call_declaration(source, location, callable)?
    } else {
        location
    };
    let Some(list) = crate::select::field_list(&owner.node)
        .filter(|l| !constructor || ast::TupleFieldList::can_cast(l.kind()))
    else {
        return Ok(Vec::new());
    };
    let refers = |at: &Location, path: &str| references_type(source, at, path, owner);
    if matches!(
        list.kind(),
        SyntaxKind::RECORD_FIELD_LIST
            | SyntaxKind::RECORD_EXPR_FIELD_LIST
            | SyntaxKind::RECORD_PAT_FIELD_LIST
    ) {
        let mut names = vec![name.to_owned()];
        for usage in source.roots() {
            if let Some(pattern) = ast::RecordPat::cast(usage.node.clone())
                && pattern
                    .path()
                    .is_some_and(|path| refers(&usage, &path_name(&path)))
                && let Some(fields) = pattern.record_pat_field_list()
            {
                for field in fields.fields() {
                    if field
                        .pat()
                        .is_some_and(|pattern| binding_name(pattern, name))
                        && let Some(field) = field.name_ref()
                    {
                        names.push(field.text().to_string());
                    }
                }
            }
        }
        return Ok(list
            .children()
            .filter(|field| {
                let member = ra_ap_syntax::match_ast! {match field {
                    ast::RecordField(f) => f.name().map(|n|n.to_string()),
                    ast::RecordExprField(f) => f.field_name().map(|n|n.to_string()),
                    ast::RecordPatField(f) => f.field_name().map(|n|n.to_string()),
                    _ => None,
                }};
                member.is_some_and(|n| names.iter().any(|name| ident(name) == ident(&n)))
            })
            .map(|field| location.at(field))
            .collect());
    }
    let fields: Vec<_> = list
        .children()
        .filter(|n| ast::TupleField::can_cast(n.kind()) || ast::Type::can_cast(n.kind()))
        .collect();
    let mut positions = HashSet::new();
    for (_, usage) in declarations(source) {
        if let Some(pattern) = ast::TupleStructPat::cast(usage.node.clone())
            && usage.node == usage.root
            && pattern
                .path()
                .is_some_and(|path| refers(&usage, &path_name(&path)))
        {
            for (index, field) in tuple_pattern_bindings(pattern.fields(), fields.len())? {
                if binding_name(field, name) {
                    positions.insert(index);
                }
            }
        }
        if let Some(function) = ast::Fn::cast(usage.node.clone())
            && function
                .name()
                .is_some_and(|function| function.text() == name)
            && usage
                .ancestors()
                .into_iter()
                .find_map(ast::Impl::cast)
                .and_then(|implementation| implementation.self_ty())
                .is_some_and(|ty| refers(&usage, &fragment::spelling(ty.syntax())))
        {
            let mut next = function.body().map(ast::Expr::BlockExpr);
            while let Some(expr) = next {
                next = match expr {
                    ast::Expr::BlockExpr(block) if block.modifier().is_none() => {
                        block.stmt_list().and_then(|list| {
                            let mut statements = list.statements();
                            match (statements.next(), statements.next(), list.tail_expr()) {
                                (None, _, tail) => tail,
                                (Some(ast::Stmt::ExprStmt(stmt)), None, None) => stmt
                                    .expr()
                                    .filter(|e| matches!(e, ast::Expr::ReturnExpr(_))),
                                _ => None,
                            }
                        })
                    }
                    ast::Expr::ParenExpr(e) => e.expr(),
                    ast::Expr::RefExpr(e) => e.expr(),
                    ast::Expr::ReturnExpr(e) => e.expr(),
                    ast::Expr::FieldExpr(field) => {
                        if field
                            .expr()
                            .is_some_and(|e| fragment::spelling(e.syntax()) == "self")
                            && let Some(index) = field
                                .name_ref()
                                .map(|n| n.text().to_string())
                                .or_else(|| field.index_token().map(|t| t.text().to_string()))
                                .and_then(|s| s.parse::<usize>().ok())
                        {
                            positions.insert(index);
                        }
                        break;
                    }
                    _ => None,
                };
            }
        }
    }
    let members: Option<Vec<_>> = ast::TupleStructPat::cast(location.node.clone())
        .map(|p| p.fields().map(|p| p.syntax().clone()).collect())
        .or_else(|| {
            arguments(&location.node).map(|args| args.args().map(|e| e.syntax().clone()).collect())
        });
    let mut found = Vec::new();
    for (i, field) in fields
        .iter()
        .enumerate()
        .filter(|(i, _)| positions.contains(i))
    {
        if let Some(members) = &members {
            if let Some(j) =
                parameters::corresponding(&fields, members, &[i], source, owner, location)?
            {
                found.push(location.at(members[j].clone()));
            }
        } else {
            found.push(location.at(field.clone()));
        }
    }
    Ok(found)
}

fn binding_name(pattern: ast::Pat, name: &str) -> bool {
    matches!(pattern, ast::Pat::IdentPat(p) if p.pat().is_none() && p.name().is_some_and(|n|ident(n.text())==ident(name)))
}
