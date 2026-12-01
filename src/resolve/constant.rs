use ra_ap_syntax::{
    AstNode, NodeOrToken, SyntaxNode, SyntaxToken, ast,
    ast::{HasGenericArgs, HasVisibility},
};

use super::{
    Bindings, GenericBinding, Location, Namespace, fragment, module_path, path_name, qualified,
    symbol,
};

#[derive(Clone)]
pub(super) struct Argument {
    site: Location,
    node: SyntaxNode,
    env: Bindings,
}

enum Part {
    Token(SyntaxToken),
    Path(ast::Path, Namespace, symbol::Binding),
    Argument(Argument),
    Opaque(SyntaxNode, Location),
}

impl Argument {
    pub(super) fn new(site: &Location, mut node: SyntaxNode, env: Bindings) -> Self {
        loop {
            let inner = ast::ParenExpr::cast(node.clone())
                .and_then(|p| p.expr())
                .or_else(|| {
                    let block = ast::BlockExpr::cast(node.clone())?;
                    let list = block.stmt_list()?;
                    (block.modifier().is_none()
                        && list.statements().next().is_none()
                        && !list
                            .syntax()
                            .children()
                            .any(|n| ast::Attr::can_cast(n.kind())))
                    .then(|| list.tail_expr())?
                });
            let Some(inner) = inner else { break };
            node = inner.syntax().clone();
        }
        Self {
            site: site.clone(),
            node,
            env,
        }
    }

    fn parts(&self, defs: &[Location]) -> Vec<Part> {
        let mut parts = Vec::new();
        self.collect(defs, self.node.clone(), &mut parts);
        if let [Part::Argument(arg)] = parts.as_slice() {
            return arg.parts(defs);
        }
        parts
    }

    fn collect(&self, defs: &[Location], node: SyntaxNode, parts: &mut Vec<Part>) {
        let at = || {
            if node.ancestors().last().as_ref() == Some(&self.site.root) {
                self.site.at(node.clone())
            } else {
                self.site.clone()
            }
        };
        if let Some(path) = ast::Path::cast(node.clone()) {
            if path
                .segments()
                .all(|s| s.generic_arg_list().is_none() && s.type_anchor().is_none())
            {
                let name = path_name(&path);
                // A bare const argument is parsed as a type until its parameter is known.
                let ns = if node == self.node {
                    Namespace::Value
                } else {
                    symbol::path_namespace(&path).unwrap_or(Namespace::Value)
                };
                let bindings =
                    symbol::lookup(defs, &at(), &name, Some(ns), &mut Default::default());
                if let [b] = bindings.as_slice() {
                    if b.declaration.node.kind() == ra_ap_syntax::SyntaxKind::CONST_PARAM
                        && b.unresolved.is_none()
                        && let Some((_, GenericBinding::Const(arg))) =
                            self.env.iter().find(|(k, _)| k == &name)
                    {
                        parts.push(Part::Argument(arg.clone()));
                    } else {
                        parts.push(Part::Path(path, ns, b.clone()));
                    }
                    return;
                }
            }
            parts.push(Part::Opaque(node.clone(), at()));
            return;
        }
        if ast::MacroCall::can_cast(node.kind()) {
            parts.push(Part::Opaque(node.clone(), at()));
            return;
        }
        for child in node.children_with_tokens() {
            match child {
                NodeOrToken::Node(n) => self.collect(defs, n, parts),
                NodeOrToken::Token(t) => parts.push(Part::Token(t)),
            }
        }
    }

    #[cfg(feature = "expand")]
    pub(super) fn parameter(&self, defs: &[Location]) -> Option<Location> {
        let parts = self.parts(defs);
        let [Part::Path(_, _, b)] = parts.as_slice() else {
            return None;
        };
        (b.unresolved.is_none() && ast::ConstParam::can_cast(b.declaration.node.kind()))
            .then(|| b.declaration.clone())
    }

    #[cfg(feature = "expand")]
    pub(super) fn same(&self, defs: &[Location], other: &Self) -> bool {
        fn literal(part: &Part) -> Option<SyntaxToken> {
            match part {
                Part::Token(t) => Some(t.clone()),
                Part::Path(_, _, b) if b.unresolved.is_none() => {
                    let ast::Expr::Literal(l) =
                        ast::Const::cast(b.declaration.node.clone())?.body()?
                    else {
                        return None;
                    };
                    Some(l.token())
                }
                _ => None,
            }
        }
        use ra_ap_syntax::ast::AstToken;
        let significant = |arg: &Self| {
            let mut parts = arg.parts(defs);
            parts.retain(|p| !matches!(p, Part::Token(t) if t.kind().is_trivia()));
            parts
        };
        let left = significant(self);
        let right = significant(other);
        if let ([a], [b]) = (left.as_slice(), right.as_slice())
            && let Some((a, b)) = literal(a).zip(literal(b))
        {
            if let Some((a, b)) = ast::IntNumber::cast(a.clone())
                .and_then(|n| n.value().ok())
                .zip(ast::IntNumber::cast(b.clone()).and_then(|n| n.value().ok()))
            {
                return a == b;
            }
            return a.text() == b.text();
        }
        left.len() == right.len()
            && left.iter().zip(&right).all(|(a, b)| match (a, b) {
                (Part::Path(_, _, a), Part::Path(_, _, b)) => a.same_target(b),
                (Part::Opaque(a, at), Part::Opaque(b, bt)) => {
                    a == b && at == bt && std::rc::Rc::ptr_eq(&self.env, &other.env)
                }
                (Part::Argument(a), Part::Argument(b)) => a.same(defs, b),
                (Part::Token(a), Part::Token(b)) => a.text() == b.text(),
                _ => false,
            })
    }

    pub(super) fn render_expr(
        &self,
        defs: &[Location],
        target: &super::Destination,
    ) -> Option<String> {
        let text = self.text(defs, target, &mut Vec::new())?;
        fragment::expression(&text, target.edition).ok()?;
        Some(text)
    }

    pub(super) fn render_const_arg(
        &self,
        defs: &[Location],
        target: &super::Destination,
    ) -> Option<String> {
        let text = self.render_expr(defs, target)?;
        let expr = fragment::expression(&text, target.edition).ok()?;
        if matches!(&expr, ast::Expr::Literal(_) | ast::Expr::BlockExpr(_))
            || matches!(
                &expr,
                ast::Expr::PathExpr(p) if p.path().and_then(|p| p.as_single_name_ref()).is_some()
            )
        {
            Some(text)
        } else {
            Some(format!("{{ {text} }}"))
        }
    }

    pub(super) fn render(
        &self,
        defs: &[Location],
        target: &super::Destination,
        segment: Option<&ast::PathSegment>,
    ) -> Option<String> {
        let parent = segment?.parent_path().syntax().parent()?;
        if ast::PathType::can_cast(parent.kind())
            && parent
                .parent()
                .is_some_and(|p| ast::TypeArg::can_cast(p.kind()))
        {
            return self.render_const_arg(defs, target);
        }
        let text = self.render_expr(defs, target)?;
        let expr = fragment::expression(&text, target.edition).ok()?;
        Some(
            if parent
                .parent()
                .is_some_and(|p| expr.needs_parens_in_place_of(&p, &parent))
            {
                format!("({text})")
            } else {
                text
            },
        )
    }

    fn text(
        &self,
        defs: &[Location],
        target: &super::Destination,
        active: &mut Vec<Location>,
    ) -> Option<String> {
        self.parts(defs)
            .iter()
            .map(|part| match part {
                Part::Token(t) => Some(t.text().to_owned()),
                Part::Opaque(node, at) => (at == target.site).then(|| node.to_string()),
                Part::Argument(arg) => Some(format!("({})", arg.text(defs, target, active)?)),
                Part::Path(path, ns, b) => {
                    let name = path_name(path);
                    let decl = &b.declaration;
                    let same =
                        symbol::lookup(defs, target, &name, Some(*ns), &mut Default::default());
                    let keep_rel = (!name.starts_with("self::") && !name.starts_with("super::"))
                        || module_path(&self.site) == module_path(target);
                    if keep_rel
                        && matches!(same.as_slice(), [found] if found.same_target(b)
                            && (!name.contains("::") || b.unresolved.is_some() || !found.imports.is_empty() || accessible(decl, target)))
                        || b.unresolved.is_none() && ast::ConstParam::can_cast(decl.node.kind())
                    {
                        return Some(path.to_string());
                    }
                    if let Some(external) = &b.unresolved {
                        if *ns == Namespace::Type && b.imports.is_empty() && path.as_single_name_ref().is_some()
                            && matches!(same.as_slice(), [other] if other.unresolved.is_some() && other.imports.is_empty())
                        {
                            return Some(path.to_string());
                        }
                        return (!b.imports.is_empty() || name.starts_with("::"))
                            .then(|| format!("::{}", external.trim_start_matches("::")));
                    }
                    let full = [decl.module.clone(), qualified(decl)]
                        .into_iter()
                        .filter(|p| !p.is_empty())
                        .collect::<Vec<_>>()
                        .join("::");
                    if accessible(decl, target) {
                        return Some(format!("crate::{full}"));
                    }
                    let c = ast::Const::cast(decl.node.clone())?;
                    let ty = super::ScopedType::new(decl, c.ty()?);
                    let expr = c.body()?;
                    if let ast::Expr::Literal(l) = &expr {
                        match l.kind() {
                            ast::LiteralKind::IntNumber(n) if n.suffix().is_none() => {
                                let resolved = super::ScopedType::resolve(defs, &ty);
                                if let ast::Type::PathType(t) = resolved.ty
                                    && let Some(name) = t.path()?.segment()?.name_ref()
                                {
                                    return Some(format!("{n}{name}"));
                                }
                            }
                            _ => return Some(l.to_string()),
                        }
                    }
                    if active.contains(decl) {
                        return None;
                    }
                    active.push(decl.clone());
                    let arg = Self::new(decl, expr.syntax().clone(), Default::default());
                    let body = arg.text(defs, target, active)?;
                    active.pop();
                    let ty = ty.render(defs, target)?;
                    Some(format!("{}::convert::identity::<{ty}>({body})",target.library))
                }
            })
            .collect()
    }
}

pub(super) fn accessible(decl: &Location, target: &Location) -> bool {
    if decl
        .ancestors()
        .iter()
        .any(|n| ast::StmtList::can_cast(n.kind()))
    {
        return false;
    }
    let target = module_path(target);
    decl.node
        .ancestors()
        .filter_map(ast::AnyHasVisibility::cast)
        .all(|item| {
            let module = match item.visibility().map(|v| v.kind()) {
                Some(ast::VisibilityKind::Pub | ast::VisibilityKind::PubCrate) => return true,
                vis => {
                    let parent = item
                        .syntax()
                        .parent()
                        .map(|p| module_path(&decl.at(p)))
                        .unwrap_or_default();
                    match vis {
                        Some(ast::VisibilityKind::PubSuper) => parent
                            .rsplit_once("::")
                            .map_or(String::new(), |(p, _)| p.to_owned()),
                        Some(ast::VisibilityKind::In(path)) => {
                            super::absolute(&path_name(&path), &parent)
                        }
                        _ => parent,
                    }
                }
            };
            module.is_empty()
                || module == target
                || target
                    .strip_prefix(&module)
                    .is_some_and(|rest| rest.starts_with("::"))
        })
}
