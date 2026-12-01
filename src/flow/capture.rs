use super::{Action, Analysis, invocation::Row};
use crate::{
    Result, Source, condition::Case, expand::Invocation, fragment, resolve, source::Location,
    symbol,
};
use ra_ap_syntax::{AstNode, SyntaxKind, SyntaxNode, ast, ast::HasName};

pub(super) fn usage(source: &Source, rows: &[Row]) -> Result<Usage> {
    let call = rows[0].1;
    let mut usages = Vec::new();
    for &(a, c, _) in rows {
        if c.statement() {
            usages.push(Usage::Statement);
            break;
        }
        if let Some(place) = normal_place(a, c, c.views.start) {
            let mode = if let Some((view, expr)) = place {
                place_usage(source, a, c, view, &expr)?
            } else {
                Usage::Value
            };
            if !usages.contains(&mode) {
                usages.push(mode);
            }
        }
    }
    Ok(match usages.as_slice() {
        [] => Usage::Value,
        [mode] => *mode,
        _ => {
            return Err(format!(
                "`{}` supplies both a borrowed place and a temporary in different targets",
                call.call()
            )
            .into());
        }
    })
}

pub(super) fn check(source: &Source, a: &Analysis, c: &Invocation, usage: Usage) -> Result<()> {
    let check = |s: &Source, c: &Invocation| {
        inspect(s, a, c, usage).map_err(|e| -> Box<dyn std::error::Error> {
            format!("`{}` at {:?}: {e}", c.call(), c.site.range()).into()
        })
    };
    if let Some(world) = &a.world {
        Case::each(std::slice::from_ref(&world.configuration), |case| {
            #[cfg(feature = "expand")]
            case.fixed.borrow_mut().clone_from(&world.fixed.borrow());
            let (s, site) = source.in_case(&c.site, case);
            check(
                &s,
                &Invocation {
                    site,
                    views: c.views.clone(),
                },
            )
        })?;
    } else {
        check(source, c)?;
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Usage {
    Statement,
    Value,
    Shared,
    Mutable,
}

enum Projection {
    Field(String),
    Index,
}

fn normal_place(a: &Analysis, c: &Invocation, view: usize) -> Option<Option<(usize, ast::Expr)>> {
    let (_, _, _, root) = a.macros.trees(view..view + 1).next()?;
    let mut node = root.clone();
    loop {
        if super::diverges(&node) {
            return None;
        }
        if let Some(call) = ast::MacroCall::cast(node.clone())
            .or_else(|| ast::MacroExpr::cast(node.clone())?.macro_call())
        {
            let (child, _, _, _) = a
                .macros
                .trees(c.views.clone())
                .find(|(_, p, site, _)| *p == view && site.node == *call.syntax())?;
            return normal_place(a, c, child);
        }
        if let Some(inner) = ast::ParenExpr::cast(node.clone())
            .and_then(|p| p.expr())
            .or_else(|| ast::MacroStmts::cast(node.clone())?.expr())
        {
            node = inner.syntax().clone();
            continue;
        }
        let is_place = matches!(
            node.kind(),
            SyntaxKind::PATH_EXPR | SyntaxKind::FIELD_EXPR | SyntaxKind::INDEX_EXPR
        ) || ast::PrefixExpr::cast(node.clone())
            .is_some_and(|p| p.op_kind() == Some(ast::UnaryOp::Deref));
        return Some(
            is_place
                .then(|| ast::Expr::cast(node))
                .flatten()
                .map(|e| (view, e)),
        );
    }
}

fn place_usage(
    source: &Source,
    a: &Analysis,
    c: &Invocation,
    place_view: usize,
    place_expr: &ast::Expr,
) -> Result<Usage> {
    if c.statement() {
        return Ok(Usage::Statement);
    }
    let defs = resolve::declarations(source)
        .into_iter()
        .map(|(_, d)| d)
        .collect::<Vec<_>>();
    let mut projections = Vec::new();
    let mut node = c.site.node.parent().ok_or("macro has no expression")?;
    while let Some(p) = node.parent() {
        if let Some(r) = ast::RefExpr::cast(p.clone()) {
            return Ok(if r.mut_token().is_some() {
                Usage::Mutable
            } else {
                Usage::Shared
            });
        }
        if let Some(bin) = ast::BinExpr::cast(p.clone())
            && matches!(bin.op_kind(), Some(ast::BinaryOp::Assignment { .. }))
            && bin.lhs().is_some_and(|e| e.syntax() == &node)
        {
            return Ok(Usage::Mutable);
        }
        if ast::BinExpr::cast(p.clone())
            .is_some_and(|bin| matches!(bin.op_kind(), Some(ast::BinaryOp::CmpOp(_))))
        {
            return Ok(Usage::Shared);
        }
        let patterns = if let Some(m) = ast::MatchExpr::cast(p.clone()) {
            m.match_arm_list()
                .into_iter()
                .flat_map(|l| l.arms())
                .filter_map(|a| a.pat())
                .collect::<Vec<_>>()
        } else {
            ast::LetStmt::cast(p.clone())
                .and_then(|l| l.pat())
                .or_else(|| ast::LetExpr::cast(p.clone())?.pat())
                .into_iter()
                .collect()
        };
        if !patterns.is_empty() {
            let ids = patterns
                .iter()
                .flat_map(|p| p.syntax().descendants().filter_map(ast::IdentPat::cast))
                .collect::<Vec<_>>();
            if ids.iter().all(|i| i.ref_token().is_some()) {
                return Ok(if ids.iter().any(|i| i.mut_token().is_some()) {
                    Usage::Mutable
                } else {
                    Usage::Shared
                });
            }
            if !patterns.iter().all(|p| {
                matches!(p, ast::Pat::IdentPat(i) if i.pat().is_none() && i.ref_token().is_none())
            }) {
                return Err(format!(
                    "the pattern applied to `{}` may move only part of its original place",
                    c.call()
                )
                .into());
            }
        }
        if let Some(m) = ast::MethodCallExpr::cast(p.clone())
            && m.receiver().is_some_and(|e| e.syntax() == &node)
        {
            let decl = resolve::call_declaration(source, &c.site.at(p), ast::Fn::can_cast)?;
            let receiver = ast::Fn::cast(decl.node)
                .and_then(|f| f.param_list()?.self_param())
                .ok_or("macro receiver has no self declaration")?;
            return Ok(receiver_usage(&receiver));
        }
        if ast::ParenExpr::can_cast(p.kind()) {
            node = p;
            continue;
        }
        if let Some(f) = ast::FieldExpr::cast(p.clone())
            && f.expr().is_some_and(|e| e.syntax() == &node)
            && let Some(name) = f.name_ref()
        {
            projections.push(Projection::Field(name.to_string()));
            node = p;
            continue;
        }
        if let Some(i) = ast::IndexExpr::cast(p.clone())
            && i.base().is_some_and(|e| e.syntax() == &node)
        {
            projections.push(Projection::Index);
            node = p;
            continue;
        }
        break;
    }
    if projections.is_empty() {
        return Ok(Usage::Value);
    }
    if node.parent().is_some_and(|p| {
        ast::CastExpr::can_cast(p.kind())
            || ast::IfExpr::cast(p.clone())
                .and_then(|e| e.condition())
                .is_some_and(|e| e.syntax() == &node)
            || ast::WhileExpr::cast(p)
                .and_then(|e| e.condition())
                .is_some_and(|e| e.syntax() == &node)
    }) {
        return Ok(Usage::Shared);
    }
    let at = c.site.at(node.clone());
    let inspector = Inspector::new(source, a, c, &defs, Usage::Shared);
    let projected_ty = resolve::expected_type(&at)
        .map(|ty| resolve::ScopedType::new(&at, ty))
        .or_else(|| {
            ast::Expr::cast(node.clone())
                .and_then(|e| resolve::scoped_value_type(source, &defs, &at, &e))
        })
        .or_else(|| {
            let mut ty = inspector.expr_type(place_view, place_expr)?;
            for step in &projections {
                ty = match step {
                    Projection::Field(name) => resolve::field_type(&defs, &ty, name)?,
                    Projection::Index => resolve::index_type(&defs, &ty)?,
                };
            }
            Some(ty)
        });
    if projected_ty.is_some_and(|t| inspector.is_copy_type(&t)) {
        return Ok(Usage::Shared);
    }
    Err(format!(
        "projecting `{}` by value may move only part of its original place",
        c.call()
    )
    .into())
}

fn receiver_usage(receiver: &ast::SelfParam) -> Usage {
    let mutability = if receiver.amp_token().is_some() {
        Some(receiver.mut_token().is_some())
    } else if let Some(ast::Type::RefType(t)) = receiver.ty() {
        Some(t.mut_token().is_some())
    } else {
        None
    };
    match mutability {
        Some(true) => Usage::Mutable,
        Some(false) => Usage::Shared,
        None => Usage::Value,
    }
}

#[derive(Clone)]
struct DeclInfo {
    decl: Location,
    ty: Option<resolve::ScopedType>,
    is_copy: bool,
    is_mut_ref: bool,
    is_mutable: bool,
}

struct Inspector<'a> {
    source: &'a Source,
    analysis: &'a Analysis,
    call: &'a Invocation,
    defs: &'a [Location],
    usage: Usage,
    decls: std::cell::RefCell<Vec<DeclInfo>>,
    graph: std::cell::RefCell<Option<Option<crate::expand::CallGraph>>>,
}

impl<'a> Inspector<'a> {
    fn new(
        source: &'a Source,
        analysis: &'a Analysis,
        call: &'a Invocation,
        defs: &'a [Location],
        usage: Usage,
    ) -> Self {
        Self {
            source,
            analysis,
            call,
            defs,
            usage,
            decls: std::cell::RefCell::new(Vec::new()),
            graph: std::cell::RefCell::new(None),
        }
    }

    fn excludes_globs(
        &self,
        site: &Location,
        name: &str,
        ns: symbol::Namespace,
        globs: &[ast::UseTree],
    ) -> bool {
        let mounted = !self.source.dependencies.is_empty();
        #[cfg(feature = "build")]
        let mounted = mounted || self.source.input.is_some();
        if !mounted {
            return false;
        }
        if self.analysis.world.is_none()
            && let Some(g) = self.analysis.macros.graph()
        {
            return g.excludes_globs(site, name, ns, globs);
        }
        let mut slot = self.graph.borrow_mut();
        let graph = slot.get_or_insert_with(|| {
            crate::expand::CallGraph::for_source(self.source, &self.call.site)
                .ok()
                .flatten()
        });
        graph
            .as_ref()
            .is_some_and(|g| g.excludes_globs(site, name, ns, globs))
    }

    fn is_copy_type(&self, ty: &resolve::ScopedType) -> bool {
        resolve::copy_type(self.defs, ty, &|site, name, ns, globs| {
            self.excludes_globs(site, name, ns, globs)
        })
    }

    fn is_lifetime_free_type(&self, ty: &resolve::ScopedType) -> bool {
        resolve::lifetime_free_type(self.defs, ty, &|site, name, ns, globs| {
            self.excludes_globs(site, name, ns, globs)
        })
    }

    fn decl_info(&self, decl: &Location) -> DeclInfo {
        if let Some(hit) = self.decls.borrow().iter().find(|d| d.decl.same(decl)) {
            return hit.clone();
        }
        let ty = declaration_type(self.source, self.defs, decl);
        let is_mut_ref = if let Some(p) = ast::SelfParam::cast(decl.node.clone())
            && p.amp_token().is_some()
        {
            p.mut_token().is_some()
        } else {
            ty.as_ref().is_some_and(|t| {
                matches!(
                    resolve::ScopedType::resolve(self.defs, t).ty,
                    ast::Type::RefType(r) if r.mut_token().is_some()
                )
            })
        };
        let is_mutable = is_mut_ref
            || ast::IdentPat::cast(decl.node.clone()).is_some_and(|p| p.mut_token().is_some())
            || ast::SelfParam::cast(decl.node.clone()).is_some_and(|p| p.mut_token().is_some());
        let is_copy = if let Some(p) = ast::SelfParam::cast(decl.node.clone())
            && p.amp_token().is_some()
        {
            p.mut_token().is_none()
        } else {
            let owner = decl.node.ancestors().find(|p| {
                !ast::Pat::can_cast(p.kind())
                    && !ast::RecordPatField::can_cast(p.kind())
                    && !ast::RecordPatFieldList::can_cast(p.kind())
            });
            if let Some(l) = owner.and_then(ast::LetStmt::cast)
                && l.ty().is_none()
                && matches!(l.initializer(), Some(ast::Expr::Literal(_)))
            {
                true
            } else {
                ty.as_ref().is_some_and(|t| self.is_copy_type(t))
            }
        };
        let info = DeclInfo {
            decl: decl.clone(),
            ty,
            is_copy,
            is_mut_ref,
            is_mutable,
        };
        self.decls.borrow_mut().push(info.clone());
        info
    }
}

fn node_available(at: &Location, node: &SyntaxNode) -> bool {
    match &at.world {
        Some(w) => w.active(&at.krate, node),
        None => Case::default().active(&at.krate, node),
    }
}

fn disjoint_branches(fn_node: &SyntaxNode, site: &Location, later: &Location) -> bool {
    let site_range = site.range();
    let later_range = later.range();
    for anc in site.ancestors().into_iter().take_while(|a| a != fn_node) {
        if let Some(if_expr) = ast::IfExpr::cast(anc.clone()) {
            let in_loop = if_expr
                .syntax()
                .ancestors()
                .take_while(|a| a != fn_node)
                .any(|a| {
                    matches!(
                        a.kind(),
                        SyntaxKind::LOOP_EXPR | SyntaxKind::WHILE_EXPR | SyntaxKind::FOR_EXPR
                    )
                });
            if !in_loop
                && let (Some(then_b), Some(else_b)) = (if_expr.then_branch(), if_expr.else_branch())
                && then_b.syntax().text_range().contains_range(site_range)
                && else_b.syntax().text_range().contains_range(later_range)
            {
                return true;
            }
        }
        if let Some(arm) = ast::MatchArm::cast(anc)
            && arm
                .expr()
                .is_some_and(|e| e.syntax().text_range().contains_range(site_range))
            && let Some(match_expr) = arm
                .syntax()
                .parent()
                .and_then(|p| p.parent())
                .and_then(ast::MatchExpr::cast)
        {
            let in_loop = match_expr
                .syntax()
                .ancestors()
                .take_while(|a| a != fn_node)
                .any(|a| {
                    matches!(
                        a.kind(),
                        SyntaxKind::LOOP_EXPR | SyntaxKind::WHILE_EXPR | SyntaxKind::FOR_EXPR
                    )
                });
            if !in_loop
                && match_expr.syntax().text_range().contains_range(later_range)
                && !arm.syntax().text_range().contains_range(later_range)
            {
                return true;
            }
        }
    }
    false
}

fn places_overlap(a: &[String], b: &[String]) -> bool {
    let n = a.len().min(b.len());
    a[..n] == b[..n]
}

fn has_repr_packed(site: &Location, decl: &Location) -> bool {
    crate::condition::has_attribute(site, decl, |meta| {
        meta.as_simple_call().is_some_and(|(name, tt)| {
            name == "repr"
                && tt
                    .syntax()
                    .children_with_tokens()
                    .filter_map(|e| e.into_token())
                    .any(|t| t.text() == "packed")
        })
    })
}

fn inspect(source: &Source, a: &Analysis, c: &Invocation, usage: Usage) -> Result<()> {
    let defs = resolve::declarations(source)
        .into_iter()
        .map(|(_, d)| d)
        .collect::<Vec<_>>();
    let inspector = Inspector::new(source, a, c, &defs, usage);
    let mut refs = Vec::new();
    for (view, _, at, tree) in a.macros.trees(c.views.clone()) {
        let mut at = at.clone();
        at.world = source.world.clone();
        for node in tree.descendants() {
            if !at.available(&node) {
                continue;
            }
            if let Some(path) = ast::PathExpr::cast(node.clone()).and_then(|e| e.path())
                && let Some(name) = path.as_single_name_ref()
            {
                let (bindings, _) = symbol::scoped(
                    &defs,
                    &at.at(node.clone()),
                    a.macros.parents(view),
                    name.text(),
                    symbol::Namespace::Value,
                );
                if let [b] = bindings.as_slice()
                    && matches!(
                        b.declaration.node.kind(),
                        SyntaxKind::IDENT_PAT | SyntaxKind::SELF_PARAM
                    )
                    && b.declaration.file_root() == &source.root
                {
                    refs.push((
                        view,
                        at.clone(),
                        node,
                        b.declaration.clone(),
                        name.to_string(),
                    ));
                }
            }
        }
    }
    for (view, at, node, decl, name) in &refs {
        let info = inspector.decl_info(decl);
        let is_owned = inspector.owned_use(*view, at, node)?;
        if is_owned && !info.is_copy && !immediate(&inspector, a, c, *view, node) {
            return Err(format!(
                "moving `{name}` into the macro's execution scope can change when it is dropped"
            )
            .into());
        }
        let returns_borrow = a
            .jumps
            .iter()
            .any(|j| inspector.in_return_borrow(*view, at, node, j));
        if returns_borrow {
            let captured_by_ref = !is_owned
                || node.ancestors().skip(1).any(|anc| {
                    ast::PrefixExpr::cast(anc)
                        .is_some_and(|e| e.op_kind() == Some(ast::UnaryOp::Deref))
                });
            if source.edition < ra_ap_syntax::Edition::Edition2021
                && !info.is_copy
                && captured_by_ref
            {
                return Err(format!(
                    "reborrowing `{name}` across the macro's execution scope requires Rust 2021 or later"
                )
                .into());
            }
            let ret_path = inspector.place_path(*view, node, decl);
            let mut exclusive = false;
            for (v2, at2, node2, decl2, _) in &refs {
                if decl2.same(decl)
                    && places_overlap(&ret_path, &inspector.place_path(*v2, node2, decl))
                    && inspector.mutably_uses(*v2, at2, node2, decl)?
                {
                    exclusive = true;
                    break;
                }
            }
            if let Some(f) = c.site.ancestors().into_iter().find_map(ast::Fn::cast) {
                for r in c.site.at(f.syntax().clone()).descendants() {
                    if r.range().start() < c.site.range().end() {
                        continue;
                    }
                    let matched = ast::PathExpr::cast(r.node.clone())
                        .and_then(|p| p.path()?.as_single_name_ref())
                        .is_some_and(|n| n.text() == name)
                        && symbol::locals(&r, name, Some(symbol::Namespace::Value))
                            .is_some_and(|(d, _)| d.same(decl));
                    if !matched || disjoint_branches(f.syntax(), &c.site, &r) {
                        continue;
                    }
                    let later_path = inspector.place_path(0, &r.node, decl);
                    if !places_overlap(&ret_path, &later_path)
                        || !r.ancestors().iter().all(|anc| node_available(&r, anc))
                    {
                        continue;
                    }
                    if exclusive {
                        return Err(format!(
                            "the exclusive borrow of `{name}` in the macro conflicts with its later use"
                        )
                        .into());
                    }
                    let moved_non_copy = inspector.owned_use(0, &r, &r.node)?
                        && !inspector.projected_place_is_copy(&r, &r.node, decl);
                    if inspector.mutably_uses(0, &r, &r.node, decl)? || moved_non_copy {
                        return Err(format!(
                            "the borrow of `{name}` returned by the macro conflicts with its later mutation"
                        )
                        .into());
                    }
                }
            }
        }
    }
    inspector.inspect_root(c.views.start, true, usage != Usage::Statement)
}

fn immediate(
    inspector: &Inspector,
    a: &Analysis,
    c: &Invocation,
    mut view: usize,
    node: &SyntaxNode,
) -> bool {
    let mut n = node.clone();
    loop {
        while let Some(p) = n.parent() {
            let first = || p.children().find(|n| !ast::Attr::can_cast(n.kind())) == Some(n.clone());
            let immediate = match p.kind() {
                SyntaxKind::RETURN_EXPR
                | SyntaxKind::EXPR_STMT
                | SyntaxKind::PAREN_EXPR
                | SyntaxKind::MACRO_EXPR
                | SyntaxKind::CAST_EXPR => true,
                SyntaxKind::BLOCK_EXPR => {
                    ast::BlockExpr::cast(p.clone()).is_some_and(|b| b.modifier().is_none())
                }
                SyntaxKind::ARG_LIST
                | SyntaxKind::MACRO_STMTS
                | SyntaxKind::STMT_LIST
                | SyntaxKind::TUPLE_EXPR => first(),
                SyntaxKind::CALL_EXPR => {
                    ast::ArgList::can_cast(n.kind())
                        && ast::CallExpr::cast(p.clone())
                            .and_then(|f| f.expr())
                            .is_some_and(|e| matches!(e, ast::Expr::PathExpr(_)))
                }
                SyntaxKind::METHOD_CALL_EXPR => ast::MethodCallExpr::cast(p.clone())
                    .and_then(|m| m.receiver())
                    .is_some_and(|r| r.syntax() == &n),
                SyntaxKind::ARRAY_EXPR => {
                    ast::ArrayExpr::cast(p.clone()).is_some_and(|arr| match arr.kind() {
                        ast::ArrayExprKind::ElementList(mut el) => {
                            el.next().is_some_and(|e| e.syntax() == &n)
                        }
                        ast::ArrayExprKind::Repeat { initializer, .. } => {
                            initializer.is_some_and(|e| e.syntax() == &n)
                        }
                    })
                }
                SyntaxKind::RECORD_EXPR_FIELD => ast::RecordExprField::cast(p.clone())
                    .and_then(|f| f.expr())
                    .is_some_and(|e| e.syntax() == &n),
                SyntaxKind::RECORD_EXPR_FIELD_LIST => first(),
                SyntaxKind::RECORD_EXPR => ast::RecordExprFieldList::can_cast(n.kind()),
                SyntaxKind::LET_STMT => ast::LetStmt::cast(p.clone()).is_some_and(|stmt| {
                    stmt.initializer().is_some_and(|e| e.syntax() == &n)
                        && stmt.let_else().is_none()
                        && stmt
                            .pat()
                            .is_some_and(|pat| inspector.pat_moves_all(view, &pat, false))
                }),
                SyntaxKind::MATCH_EXPR => ast::MatchExpr::cast(p.clone()).is_some_and(|m| {
                    m.expr().is_some_and(|e| e.syntax() == &n)
                        && inspector.moves_whole_scrutinee(view, &m)
                }),
                _ => false,
            };
            if !immediate {
                return false;
            }
            n = p;
        }
        if view == c.views.start {
            return true;
        }
        let (_, parent, at, _) = a.macros.trees(view..view + 1).next().unwrap();
        view = parent;
        n = at.node.clone();
    }
}

impl Inspector<'_> {
    fn view_site(&self, view: usize) -> Location {
        let mut site = if view == 0 {
            Location::root(self.source.root.clone(), self.source.edition)
        } else {
            self.analysis
                .macros
                .trees(view..view + 1)
                .next()
                .unwrap()
                .2
                .clone()
        };
        site.world = self.source.world.clone();
        site
    }

    fn moves_whole_scrutinee(&self, view: usize, m: &ast::MatchExpr) -> bool {
        let Some(list) = m.match_arm_list() else {
            return false;
        };
        if list.arms().next().is_none() {
            return false;
        }
        let allow_unit_variant = m.expr().is_some_and(|scrutinee| {
            if let Some(st) = self.expr_type(view, &scrutinee) {
                let resolved = resolve::ScopedType::resolve(self.defs, &st);
                if let ast::Type::PathType(pt) = &resolved.ty
                    && let Some(path) = pt.path()
                {
                    let name = resolve::path_name(&path);
                    let hits = symbol::lookup(
                        self.defs,
                        &resolved.site,
                        &name,
                        Some(symbol::Namespace::Type),
                        &mut Default::default(),
                    );
                    return match hits.as_slice() {
                        [b] if b.unresolved.is_none() => {
                            b.declaration.node.kind() == SyntaxKind::ENUM
                                && !self.enum_has_drop_impl(&b.declaration)
                        }
                        _ => matches!(
                            hits.first()
                                .and_then(|b| b.unresolved.as_deref())
                                .unwrap_or(&name)
                                .trim_start_matches("::"),
                            "Option"
                                | "core::option::Option"
                                | "std::option::Option"
                                | "Result"
                                | "core::result::Result"
                                | "std::result::Result"
                                | "Poll"
                                | "core::task::Poll"
                                | "std::task::Poll"
                                | "ControlFlow"
                                | "core::ops::ControlFlow"
                                | "std::ops::ControlFlow"
                        ),
                    };
                }
            }
            list.arms().any(|arm| {
                matches!(
                    arm.pat(),
                    Some(ast::Pat::TupleStructPat(tp))
                        if tp.path().is_some_and(|p| {
                            matches!(
                                resolve::path_name(&p).trim_start_matches("::"),
                                "Some"
                                    | "core::option::Option::Some"
                                    | "std::option::Option::Some"
                                    | "Ready"
                                    | "core::task::Poll::Ready"
                                    | "std::task::Poll::Ready"
                            )
                        })
                )
            })
        });
        list.arms().all(|arm| {
            arm.guard().is_none()
                && arm
                    .pat()
                    .is_some_and(|pat| self.pat_moves_all(view, &pat, allow_unit_variant))
        })
    }

    fn enum_has_drop_impl(&self, target_decl: &Location) -> bool {
        for imp_loc in self
            .defs
            .iter()
            .filter(|d| d.node.kind() == SyntaxKind::IMPL)
        {
            let Some(imp) = ast::Impl::cast(imp_loc.node.clone()) else {
                continue;
            };
            let Some(ast::Type::PathType(trait_pt)) = imp.trait_() else {
                continue;
            };
            let Some(trait_path) = trait_pt.path() else {
                continue;
            };
            let tname = resolve::path_name(&trait_path);
            if !matches!(
                tname.trim_start_matches("::"),
                "Drop" | "core::ops::Drop" | "std::ops::Drop" | "core::ops::drop::Drop"
            ) && !tname.ends_with("::Drop")
            {
                continue;
            }
            let Some(ast::Type::PathType(self_pt)) = imp.self_ty() else {
                continue;
            };
            let Some(self_path) = self_pt.path() else {
                continue;
            };
            let self_hits = symbol::lookup(
                self.defs,
                imp_loc,
                &resolve::path_name(&self_path),
                Some(symbol::Namespace::Type),
                &mut Default::default(),
            );
            if matches!(self_hits.as_slice(), [sb] if sb.unresolved.is_none() && sb.declaration.same(target_decl))
            {
                return true;
            }
        }
        false
    }

    fn pat_moves_all(&self, view: usize, pat: &ast::Pat, allow_unit_variant: bool) -> bool {
        let site = self.view_site(view);
        match pat {
            ast::Pat::IdentPat(i) => {
                if i.ref_token().is_some() {
                    return false;
                }
                if i.pat().is_none()
                    && i.mut_token().is_none()
                    && let Some(name) = i.name()
                {
                    let hits = symbol::lookup(
                        self.defs,
                        &site,
                        name.text(),
                        Some(symbol::Namespace::Value),
                        &mut Default::default(),
                    );
                    if hits.iter().any(|b| {
                        b.unresolved.is_none() && b.declaration.node.kind() == SyntaxKind::CONST
                    }) {
                        return false;
                    }
                    if hits.iter().any(|b| {
                        b.unresolved.is_none()
                            && matches!(
                                b.declaration.node.kind(),
                                SyntaxKind::STRUCT | SyntaxKind::VARIANT
                            )
                    }) || matches!(name.text(), "None" | "Pending")
                        && hits.iter().all(|b| b.unresolved.is_some())
                    {
                        return allow_unit_variant;
                    }
                }
                i.pat()
                    .as_ref()
                    .is_none_or(|inner| self.pat_moves_all(view, inner, allow_unit_variant))
            }
            ast::Pat::PathPat(pp) => {
                allow_unit_variant
                    && pp.path().is_some_and(|path| {
                        let hits = symbol::lookup(
                            self.defs,
                            &site,
                            &resolve::path_name(&path),
                            Some(symbol::Namespace::Value),
                            &mut Default::default(),
                        );
                        !hits.iter().any(|b| {
                            b.unresolved.is_none() && b.declaration.node.kind() == SyntaxKind::CONST
                        })
                    })
            }
            ast::Pat::ParenPat(p) => p
                .pat()
                .is_some_and(|inner| self.pat_moves_all(view, &inner, allow_unit_variant)),
            ast::Pat::OrPat(o) => {
                o.pats().next().is_some()
                    && o.pats()
                        .all(|inner| self.pat_moves_all(view, &inner, allow_unit_variant))
            }
            ast::Pat::TuplePat(t) => t
                .fields()
                .all(|f| self.pat_moves_all(view, &f, allow_unit_variant)),
            ast::Pat::TupleStructPat(t) => t
                .fields()
                .all(|f| self.pat_moves_all(view, &f, allow_unit_variant)),
            ast::Pat::RecordPat(r) => r.record_pat_field_list().is_some_and(|l| {
                l.rest_pat().is_none()
                    && l.fields().all(|f| {
                        f.pat().is_some_and(|inner| {
                            self.pat_moves_all(view, &inner, allow_unit_variant)
                        })
                    })
            }),
            _ => false,
        }
    }

    fn in_return_borrow(
        &self,
        mut view: usize,
        at: &Location,
        node: &SyntaxNode,
        jump: &super::Jump,
    ) -> bool {
        if !matches!(jump.action, Action::Return) {
            return false;
        }
        let mut cur_at = at.clone();
        let mut cur = node.clone();
        let mut steps = Vec::new();
        loop {
            if view == jump.view {
                if !jump
                    .location
                    .node
                    .text_range()
                    .contains_range(cur.text_range())
                {
                    return false;
                }
                for anc in cur.ancestors().take_while(|n| n != &jump.location.node) {
                    steps.push((view, cur_at.clone(), anc));
                }
                break;
            }
            if view == 0 || view <= self.call.views.start {
                return false;
            }
            for anc in cur.ancestors() {
                steps.push((view, cur_at.clone(), anc));
            }
            let Some((_, parent, call_site, _)) = self.analysis.macros.trees(view..view + 1).next()
            else {
                return false;
            };
            view = parent;
            cur_at = call_site.clone();
            cur_at.world = self.source.world.clone();
            cur = cur_at.node.clone();
        }
        if self
            .analysis
            .exits
            .iter()
            .find(|e| e.matches(&jump.action, &jump.target))
            .and_then(|e| e.ty.as_deref())
            .and_then(|s| fragment::ty(s, self.source.edition).ok())
            .is_some_and(|t| self.is_lifetime_free_type(&resolve::ScopedType::new(&jump.target, t)))
        {
            return false;
        }
        !steps
            .iter()
            .enumerate()
            .any(|(idx, (step_view, _, step_node))| {
                let Some(expr) = ast::Expr::cast(step_node.clone()) else {
                    return false;
                };
                steps[idx + 1..].iter().all(|(_, _, anc)| {
                    !ast::RefExpr::can_cast(anc.kind())
                        && !ast::MethodCallExpr::can_cast(anc.kind())
                }) && self
                    .expr_type(*step_view, &expr)
                    .is_some_and(|t| self.is_lifetime_free_type(&t))
            })
    }

    fn place_path(&self, mut view: usize, node: &SyntaxNode, decl: &Location) -> Vec<String> {
        if self.source.edition < ra_ap_syntax::Edition::Edition2021 {
            return Vec::new();
        }
        let mut cur_ty = self.decl_info(decl).ty;
        let mut n = node.clone();
        let mut path = Vec::new();
        loop {
            while let Some(p) = n.parent() {
                if ast::ParenExpr::can_cast(p.kind())
                    || ast::MacroExpr::can_cast(p.kind())
                    || ast::MacroStmts::cast(p.clone())
                        .and_then(|s| s.expr())
                        .is_some_and(|e| e.syntax() == &n)
                {
                    n = p;
                    continue;
                }
                if ast::PrefixExpr::cast(p.clone())
                    .is_some_and(|e| e.op_kind() == Some(ast::UnaryOp::Deref))
                {
                    let Some(ct) = &cur_ty else {
                        return path;
                    };
                    let resolved = resolve::ScopedType::resolve(self.defs, ct);
                    let ast::Type::RefType(rt) = &resolved.ty else {
                        return path;
                    };
                    let Some(inner) = rt.ty() else {
                        return path;
                    };
                    cur_ty = Some(resolved.child(inner));
                    path.push("*".to_owned());
                    n = p;
                    continue;
                }
                if let Some(f) = ast::FieldExpr::cast(p.clone())
                    && f.expr().is_some_and(|e| e.syntax() == &n)
                {
                    let Some(fname) = f.name_ref() else {
                        return path;
                    };
                    let Some(mut ct) = cur_ty.clone() else {
                        return path;
                    };
                    loop {
                        let resolved = resolve::ScopedType::resolve(self.defs, &ct);
                        if let ast::Type::RefType(rt) = &resolved.ty {
                            let Some(inner) = rt.ty() else {
                                return path;
                            };
                            ct = resolved.child(inner);
                            path.push("*".to_owned());
                        } else {
                            ct = resolved;
                            break;
                        }
                    }
                    let disjointable = match &ct.ty {
                        ast::Type::TupleType(_) => true,
                        ast::Type::PathType(pt) => pt.path().is_some_and(|pp| {
                            let hits = symbol::lookup(
                                self.defs,
                                &ct.site,
                                &resolve::path_name(&pp),
                                Some(symbol::Namespace::Type),
                                &mut std::collections::HashSet::new(),
                            );
                            matches!(
                                hits.as_slice(),
                                [b] if b.unresolved.is_none()
                                    && b.declaration.node.kind() == SyntaxKind::STRUCT
                                    && !has_repr_packed(&self.call.site, &b.declaration)
                            )
                        }),
                        _ => false,
                    };
                    if !disjointable {
                        return path;
                    }
                    let Some(next_ty) = resolve::field_type(self.defs, &ct, fname.text()) else {
                        return path;
                    };
                    path.push(resolve::ident(fname.text()).to_owned());
                    cur_ty = Some(next_ty);
                    n = p;
                    continue;
                }
                return path;
            }
            if view == 0 || view == self.call.views.start {
                return path;
            }
            let (_, parent, call_site, _) =
                self.analysis.macros.trees(view..view + 1).next().unwrap();
            view = parent;
            n = call_site.node.clone();
        }
    }

    fn projected_place_is_copy(&self, r: &Location, node: &SyntaxNode, decl: &Location) -> bool {
        let mut top = node.clone();
        while let Some(p) = top.parent() {
            if ast::ParenExpr::can_cast(p.kind())
                || ast::FieldExpr::can_cast(p.kind())
                || ast::PrefixExpr::cast(p.clone())
                    .is_some_and(|e| e.op_kind() == Some(ast::UnaryOp::Deref))
                || ast::IndexExpr::cast(p.clone())
                    .and_then(|e| e.base())
                    .is_some_and(|e| e.syntax() == &top)
            {
                top = p;
                continue;
            }
            break;
        }
        if top == *node {
            return self.decl_info(decl).is_copy;
        }
        ast::Expr::cast(top).is_some_and(|e| self.copy_expr(0, r, &e))
    }

    fn owned_use(&self, mut view: usize, at: &Location, node: &SyntaxNode) -> Result<bool> {
        let mut cur_at = at.clone();
        let mut n = node.clone();
        loop {
            while let Some(p) = n.parent() {
                if ast::RefExpr::can_cast(p.kind()) {
                    return Ok(false);
                }
                if ast::BinExpr::cast(p.clone()).is_some_and(|b| {
                    matches!(b.op_kind(), Some(ast::BinaryOp::CmpOp(_)))
                        || matches!(b.op_kind(), Some(ast::BinaryOp::Assignment { .. }))
                            && b.lhs().is_some_and(|e| e.syntax() == &n)
                }) {
                    return Ok(false);
                }
                if let Some(m) = ast::MethodCallExpr::cast(p.clone())
                    && m.receiver().is_some_and(|e| e.syntax() == &n)
                    && let Some(method) = self.resolve_method(view, &cur_at, &m)?
                    && let Some(receiver) = method
                        .declaration
                        .and_then(|d| ast::Fn::cast(d.node)?.param_list()?.self_param())
                {
                    return Ok(receiver_usage(&receiver) == Usage::Value);
                }
                if ast::ParenExpr::can_cast(p.kind())
                    || ast::MacroExpr::can_cast(p.kind())
                    || ast::FieldExpr::can_cast(p.kind())
                    || ast::PrefixExpr::cast(p.clone())
                        .is_some_and(|e| e.op_kind() == Some(ast::UnaryOp::Deref))
                    || ast::IndexExpr::cast(p.clone())
                        .and_then(|e| e.base())
                        .is_some_and(|e| e.syntax() == &n)
                    || ast::MacroStmts::cast(p.clone())
                        .and_then(|s| s.expr())
                        .is_some_and(|e| e.syntax() == &n)
                {
                    n = p;
                    continue;
                }
                return Ok(true);
            }
            if view == 0 || view == self.call.views.start {
                return Ok(!(view == self.call.views.start
                    && matches!(self.usage, Usage::Shared | Usage::Mutable)));
            }
            let (_, parent, call_site, _) =
                self.analysis.macros.trees(view..view + 1).next().unwrap();
            view = parent;
            cur_at = call_site.clone();
            cur_at.world = self.source.world.clone();
            n = cur_at.node.clone();
        }
    }

    fn mutably_uses(
        &self,
        mut view: usize,
        at: &Location,
        node: &SyntaxNode,
        decl: &Location,
    ) -> Result<bool> {
        let mut cur_at = at.clone();
        let mut n = node.clone();
        let mut projected = false;
        loop {
            while let Some(p) = n.parent() {
                if let Some(r) = ast::RefExpr::cast(p.clone()) {
                    return Ok(r.mut_token().is_some());
                }
                if let Some(b) = ast::BinExpr::cast(p.clone()) {
                    if matches!(b.op_kind(), Some(ast::BinaryOp::Assignment { .. }))
                        && b.lhs().is_some_and(|e| e.syntax() == &n)
                    {
                        return Ok(true);
                    }
                    if matches!(b.op_kind(), Some(ast::BinaryOp::CmpOp(_))) {
                        return Ok(false);
                    }
                }
                if let Some(m) = ast::MethodCallExpr::cast(p.clone())
                    && m.receiver().is_some_and(|e| e.syntax() == &n)
                {
                    if let Some(method) = self.resolve_method(view, &cur_at, &m)?
                        && let Some(receiver) = method
                            .declaration
                            .and_then(|d| ast::Fn::cast(d.node)?.param_list()?.self_param())
                    {
                        return Ok(receiver_usage(&receiver) == Usage::Mutable);
                    }
                    return Ok(self.decl_info(decl).is_mutable);
                }
                if ast::ParenExpr::can_cast(p.kind())
                    || ast::MacroExpr::can_cast(p.kind())
                    || ast::MacroStmts::cast(p.clone())
                        .and_then(|s| s.expr())
                        .is_some_and(|e| e.syntax() == &n)
                {
                    n = p;
                    continue;
                }
                if ast::FieldExpr::can_cast(p.kind())
                    || ast::PrefixExpr::cast(p.clone())
                        .is_some_and(|e| e.op_kind() == Some(ast::UnaryOp::Deref))
                    || ast::IndexExpr::cast(p.clone())
                        .and_then(|e| e.base())
                        .is_some_and(|e| e.syntax() == &n)
                {
                    projected = true;
                    n = p;
                    continue;
                }
                return Ok(if projected {
                    ast::Expr::cast(n)
                        .and_then(|e| self.expr_type(view, &e))
                        .is_some_and(|st| {
                            matches!(
                                resolve::ScopedType::resolve(self.defs, &st).ty,
                                ast::Type::RefType(r) if r.mut_token().is_some()
                            )
                        })
                } else {
                    self.decl_info(decl).is_mut_ref
                });
            }
            if view == 0 || view == self.call.views.start {
                return Ok(if projected {
                    ast::Expr::cast(n)
                        .and_then(|e| self.expr_type(view, &e))
                        .is_some_and(|st| {
                            matches!(
                                resolve::ScopedType::resolve(self.defs, &st).ty,
                                ast::Type::RefType(r) if r.mut_token().is_some()
                            )
                        })
                } else {
                    self.decl_info(decl).is_mut_ref
                });
            }
            let (_, parent, call_site, _) =
                self.analysis.macros.trees(view..view + 1).next().unwrap();
            view = parent;
            cur_at = call_site.clone();
            cur_at.world = self.source.world.clone();
            n = cur_at.node.clone();
        }
    }

    fn macro_expr(&self, view: usize, m: &ast::MacroExpr) -> Option<(usize, Location, ast::Expr)> {
        let call = m.macro_call()?;
        let (child, _, call_site, root) = self
            .analysis
            .macros
            .trees(self.call.views.clone())
            .find(|(_, parent, site, _)| *parent == view && site.node == *call.syntax())?;
        let expr = ast::Expr::cast(root.clone())
            .or_else(|| ast::MacroStmts::cast(root.clone())?.expr())?;
        let mut child_site = call_site.clone();
        child_site.world = self.source.world.clone();
        Some((child, child_site, expr))
    }

    fn resolve_method(
        &self,
        view: usize,
        at: &Location,
        m: &ast::MethodCallExpr,
    ) -> Result<Option<resolve::method::Method>> {
        let Some(name) = m.name_ref() else {
            return Ok(None);
        };
        let explicit =
            self.analysis
                .macros
                .bound(self.source, view, at, name.syntax().text_range());
        if let Some(found) = resolve::method::resolve(
            self.defs,
            &at.at(m.syntax().clone()),
            self.analysis.macros.parents(view),
            m,
            name.text(),
            explicit,
        )? {
            return Ok(Some(found));
        }
        if explicit.is_none()
            && let Some(recv) = m.receiver()
            && let Some(ty) = self
                .expr_type(view, &recv)
                .and_then(|st| resolve::ScopedType::resolve(self.defs, &st).to_ast(self.defs, at))
            && let Ok(ast::Expr::MethodCallExpr(synthetic)) =
                fragment::expression(&format!("(() as {ty}).{}()", name.text()), at.edition)
        {
            return resolve::method::resolve(
                self.defs,
                &at.at(m.syntax().clone()),
                self.analysis.macros.parents(view),
                &synthetic,
                name.text(),
                None,
            );
        }
        Ok(None)
    }

    fn expr_type(&self, view: usize, expr: &ast::Expr) -> Option<resolve::ScopedType> {
        let mut site = if view == 0 {
            Location::root(self.source.root.clone(), self.source.edition)
        } else {
            self.analysis.macros.trees(view..view + 1).next()?.2.clone()
        };
        site.world = self.source.world.clone();
        match expr {
            ast::Expr::ParenExpr(p) => self.expr_type(view, &p.expr()?),
            ast::Expr::MacroExpr(m) => {
                let (child, _, inner) = self.macro_expr(view, m)?;
                self.expr_type(child, &inner)
            }
            ast::Expr::BlockExpr(b) if b.modifier().is_none() => {
                self.expr_type(view, &b.stmt_list()?.tail_expr()?)
            }
            ast::Expr::IfExpr(i) => {
                if let Some(then_branch) = i.then_branch()
                    && !super::diverges(then_branch.syntax())
                    && let Some(tail) = then_branch.stmt_list().and_then(|l| l.tail_expr())
                {
                    return self.expr_type(view, &tail);
                }
                match i.else_branch()? {
                    ast::ElseBranch::Block(b) => self.expr_type(view, &b.stmt_list()?.tail_expr()?),
                    ast::ElseBranch::IfExpr(nested) => self.expr_type(view, &nested.into()),
                }
            }
            ast::Expr::PrefixExpr(p) if p.op_kind() == Some(ast::UnaryOp::Deref) => {
                resolve::deref_type(self.defs, &self.expr_type(view, &p.expr()?)?)
            }
            ast::Expr::RefExpr(r) => {
                let inner = self.expr_type(view, &r.expr()?)?;
                let wrapped = fragment::ty(
                    &format!(
                        "&{}{}",
                        if r.mut_token().is_some() { "mut " } else { "" },
                        inner.ty
                    ),
                    inner.site.edition,
                )
                .ok()?;
                Some(inner.child(wrapped))
            }
            ast::Expr::FieldExpr(f) => resolve::field_type(
                self.defs,
                &self.expr_type(view, &f.expr()?)?,
                f.name_ref()?.text(),
            ),
            ast::Expr::IndexExpr(i) => {
                resolve::index_type(self.defs, &self.expr_type(view, &i.base()?)?)
            }
            ast::Expr::CastExpr(c) => Some(resolve::ScopedType::new(
                &site.at(expr.syntax().clone()),
                c.ty()?,
            )),
            ast::Expr::PathExpr(p) => {
                let (bindings, _) = symbol::scoped(
                    self.defs,
                    &site.at(expr.syntax().clone()),
                    self.analysis.macros.parents(view),
                    &resolve::path_name(&p.path()?),
                    symbol::Namespace::Value,
                );
                let [b] = bindings.as_slice() else {
                    return None;
                };
                if b.unresolved.is_some() {
                    return None;
                }
                if b.declaration.file_root() == &self.source.root
                    && matches!(
                        b.declaration.node.kind(),
                        SyntaxKind::IDENT_PAT | SyntaxKind::SELF_PARAM
                    )
                {
                    return self.decl_info(&b.declaration).ty;
                }
                declaration_type(self.source, self.defs, &b.declaration)
            }
            _ => resolve::scoped_value_type(self.source, self.defs, &site, expr),
        }
    }

    fn pointer_or_ref(&self, view: usize, site: &Location, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::RefExpr(_) => true,
            ast::Expr::ParenExpr(p) => p
                .expr()
                .is_some_and(|inner| self.pointer_or_ref(view, site, &inner)),
            ast::Expr::MacroExpr(m) => {
                self.macro_expr(view, m)
                    .is_some_and(|(child, child_site, inner)| {
                        self.pointer_or_ref(child, &child_site, &inner)
                    })
            }
            ast::Expr::BlockExpr(b) if b.modifier().is_none() => b
                .stmt_list()
                .and_then(|l| l.tail_expr())
                .is_some_and(|tail| self.pointer_or_ref(view, site, &tail)),
            ast::Expr::IfExpr(i) => {
                let then_ok = i.then_branch().is_none_or(|b| {
                    super::diverges(b.syntax())
                        || b.stmt_list()
                            .and_then(|l| l.tail_expr())
                            .is_some_and(|t| self.pointer_or_ref(view, site, &t))
                });
                let else_ok = i.else_branch().is_some_and(|b| match b {
                    ast::ElseBranch::Block(b) => {
                        super::diverges(b.syntax())
                            || b.stmt_list()
                                .and_then(|l| l.tail_expr())
                                .is_some_and(|t| self.pointer_or_ref(view, site, &t))
                    }
                    ast::ElseBranch::IfExpr(nested) => {
                        self.pointer_or_ref(view, site, &nested.into())
                    }
                });
                then_ok && else_ok
            }
            _ => self
                .expr_type(view, expr)
                .or_else(|| resolve::scoped_value_type(self.source, self.defs, site, expr))
                .is_some_and(|ty| resolve::deref_type(self.defs, &ty).is_some()),
        }
    }

    fn copy_expr(&self, view: usize, site: &Location, expr: &ast::Expr) -> bool {
        match expr {
            ast::Expr::Literal(_) | ast::Expr::RefExpr(_) => true,
            ast::Expr::ParenExpr(p) => p
                .expr()
                .is_some_and(|inner| self.copy_expr(view, site, &inner)),
            ast::Expr::MacroExpr(m) => {
                self.macro_expr(view, m)
                    .is_some_and(|(child, child_site, inner)| {
                        self.copy_expr(child, &child_site, &inner)
                    })
            }
            ast::Expr::TupleExpr(t) => t.fields().all(|inner| self.copy_expr(view, site, &inner)),
            ast::Expr::ArrayExpr(arr) => match arr.kind() {
                ast::ArrayExprKind::ElementList(mut elements) => {
                    elements.all(|inner| self.copy_expr(view, site, &inner))
                }
                ast::ArrayExprKind::Repeat { initializer, .. } => {
                    initializer.is_some_and(|inner| self.copy_expr(view, site, &inner))
                }
            },
            _ => self
                .expr_type(view, expr)
                .or_else(|| resolve::scoped_value_type(self.source, self.defs, site, expr))
                .is_some_and(|t| self.is_copy_type(&t)),
        }
    }

    fn inspect_root(&self, view: usize, outer: bool, escapes: bool) -> Result<()> {
        let (_, _, _, root) = self.analysis.macros.trees(view..view + 1).next().unwrap();
        self.scan(view, root, outer, escapes)
    }

    fn scan(&self, view: usize, n: &SyntaxNode, outer: bool, escapes: bool) -> Result<()> {
        let site = &self.call.site;
        if !site.available(n) {
            return Ok(());
        }
        if ast::MacroCall::can_cast(n.kind()) {
            for (child, parent, call_site, _) in self.analysis.macros.trees(self.call.views.clone())
            {
                if parent == view && call_site.node == *n {
                    return self.inspect_root(child, outer, escapes);
                }
            }
            return Ok(());
        }
        if outer && ast::Item::can_cast(n.kind()) {
            return Err(format!(
                "wrapping `{n}` would remove its declaration from the enclosing block"
            )
            .into());
        }
        if outer && let Some(stmt) = ast::LetStmt::cast(n.clone()) {
            let wild = stmt
                .pat()
                .is_some_and(|p| ast::WildcardPat::can_cast(p.syntax().kind()));
            let initializer = stmt.initializer();
            let extends_temporary = initializer.as_ref().is_some_and(|e| {
                e.syntax()
                    .descendants()
                    .filter_map(ast::RefExpr::cast)
                    .filter_map(|r| r.expr())
                    .any(|operand| {
                        !matches!(operand, ast::Expr::Literal(_))
                            && !stable_place(self.defs, site, &operand)
                    })
            });
            let copy = initializer
                .as_ref()
                .is_some_and(|e| self.copy_expr(view, site, e));
            if extends_temporary || !wild && !copy {
                return Err(format!(
                    "wrapping `{stmt}` would shorten its binding or temporary lifetime"
                )
                .into());
            }
            if let Some(pat) = stmt.pat() {
                for name in pat
                    .syntax()
                    .descendants()
                    .filter_map(ast::IdentPat::cast)
                    .filter_map(|i| i.name())
                {
                    if self
                        .analysis
                        .macros
                        .source_range(view, name.syntax().text_range())
                        .is_some()
                        && let Some(owner) = site.ancestors().into_iter().find_map(ast::Fn::cast)
                    {
                        let scope = crate::expand::Scope::new(
                            self.source,
                            &site.at(owner.syntax().clone()),
                        )?
                        .ok_or_else(|| {
                            format!("the enclosing scope of macro binding `{name}` is unavailable")
                        })?;
                        let range = site.range();
                        let block = site.node.ancestors().find_map(ast::StmtList::cast);
                        let captured =
                            self.analysis
                                .macros
                                .captures
                                .iter()
                                .find_map(|&(r, ref n)| {
                                    if r.start() < range.end()
                                        || resolve::ident(n) != resolve::ident(name.text())
                                        || !block.as_ref()?.syntax().text_range().contains_range(r)
                                    {
                                        return None;
                                    }
                                    let node =
                                        site.file_root().covering_element(r).ancestors().next()?;
                                    let shadow = symbol::locals(
                                        &site.at(node),
                                        n,
                                        Some(symbol::Namespace::Value),
                                    );
                                    shadow
                                        .is_none_or(|(d, _)| d.range().start() < range.start())
                                        .then_some(r)
                                });
                        if let Some(user) = scope.binding_user(range, name.text()).or(captured) {
                            return Err(format!(
                                "the binding `{name}` from this invocation is used at {user:?}"
                            )
                            .into());
                        }
                    }
                }
            }
        }
        if let Some(block) = ast::BlockExpr::cast(n.clone()) {
            if !escapes || block.modifier().is_some() {
                return Ok(());
            }
            if let Some(tail) = block.stmt_list().and_then(|l| l.tail_expr()) {
                return self.scan(view, tail.syntax(), false, true);
            }
            return Ok(());
        }
        if escapes {
            if let Some(receiver) = ast::MethodCallExpr::cast(n.clone()).and_then(|m| m.receiver())
                && !stable_place(self.defs, site, &receiver)
            {
                return Err(format!(
                    "the temporary `{receiver}` could be dropped before the surrounding expression finishes"
                )
                .into());
            }
            if let Some(operand) = ast::RefExpr::cast(n.clone()).and_then(|r| r.expr())
                && !matches!(operand, ast::Expr::Literal(_))
                && !stable_place(self.defs, site, &operand)
            {
                return Err(format!(
                    "the temporary `{operand}` could be dropped before the surrounding expression finishes"
                )
                .into());
            }
            let mut operands = Vec::new();
            if let Some(base) = ast::FieldExpr::cast(n.clone()).and_then(|f| f.expr()) {
                operands.push(base);
            } else if let Some(base) = ast::IndexExpr::cast(n.clone()).and_then(|i| i.base()) {
                operands.push(base);
            } else if let Some(inner) = ast::PrefixExpr::cast(n.clone())
                .filter(|p| p.op_kind() == Some(ast::UnaryOp::Deref))
                .and_then(|p| p.expr())
                .filter(|inner| !self.pointer_or_ref(view, site, inner))
            {
                operands.push(inner);
            } else if let Some(scrutinee) = ast::MatchExpr::cast(n.clone())
                .and_then(|m| m.expr())
                .or_else(|| ast::LetExpr::cast(n.clone())?.expr())
            {
                operands.push(scrutinee);
            } else if let Some(bin) = ast::BinExpr::cast(n.clone())
                && matches!(bin.op_kind(), Some(ast::BinaryOp::CmpOp(_)))
            {
                operands.extend(bin.lhs());
                operands.extend(bin.rhs());
            }
            for op in operands {
                if !stable_place(self.defs, site, &op)
                    && !(self.usage == Usage::Value && self.copy_expr(view, site, &op))
                {
                    return Err(format!(
                        "the temporary `{op}` could be dropped before the surrounding expression finishes"
                    )
                    .into());
                }
            }
        }
        let children_outer = outer
            && matches!(
                n.kind(),
                SyntaxKind::MACRO_STMTS | SyntaxKind::EXPR_STMT | SyntaxKind::MACRO_EXPR
            );
        for child in n.children() {
            self.scan(view, &child, children_outer, escapes)?;
        }
        Ok(())
    }
}

fn declaration_type(
    source: &Source,
    defs: &[Location],
    decl: &Location,
) -> Option<resolve::ScopedType> {
    let owner = decl.node.ancestors().find(|p| {
        !ast::Pat::can_cast(p.kind())
            && !ast::RecordPatField::can_cast(p.kind())
            && !ast::RecordPatFieldList::can_cast(p.kind())
    })?;
    if let Some(p) = ast::Param::cast(owner.clone()) {
        Some(resolve::ScopedType::new(decl, p.ty()?))
    } else if let Some(p) = ast::SelfParam::cast(owner.clone()) {
        if let Some(ty) = p.ty() {
            return Some(resolve::ScopedType::new(decl, ty));
        }
        let imp = decl.ancestors().into_iter().find_map(ast::Impl::cast)?;
        let imp_loc = decl.at(imp.syntax().clone());
        let self_ty = imp.self_ty()?;
        if p.amp_token().is_some() {
            let wrapped = fragment::ty(
                &format!(
                    "&{}{}",
                    if p.mut_token().is_some() { "mut " } else { "" },
                    self_ty
                ),
                decl.edition,
            )
            .ok()?;
            Some(resolve::ScopedType::new(&imp_loc, wrapped))
        } else {
            Some(resolve::ScopedType::new(&imp_loc, self_ty))
        }
    } else if let Some(l) = ast::LetStmt::cast(owner) {
        if let Some(ty) = l.ty() {
            Some(resolve::ScopedType::new(decl, ty))
        } else {
            resolve::scoped_value_type(source, defs, decl, &l.initializer()?)
        }
    } else {
        None
    }
}

fn stable_place(defs: &[Location], site: &Location, e: &ast::Expr) -> bool {
    match e {
        ast::Expr::PathExpr(p) => p.path().is_some_and(|p| {
            let name = resolve::path_name(&p);
            symbol::locals(site, &name, Some(symbol::Namespace::Value)).is_some()
                || matches!(
                    symbol::lookup(
                        defs,
                        site,
                        &name,
                        Some(symbol::Namespace::Value),
                        &mut std::collections::HashSet::new(),
                    )
                    .as_slice(),
                    [b] if b.unresolved.is_none() && ast::Static::can_cast(b.declaration.node.kind())
                )
        }),
        ast::Expr::FieldExpr(f) => f.expr().is_some_and(|e| stable_place(defs, site, &e)),
        ast::Expr::ParenExpr(p) => p.expr().is_some_and(|e| stable_place(defs, site, &e)),
        ast::Expr::PrefixExpr(p) => {
            p.op_kind() == Some(ast::UnaryOp::Deref)
                && p.expr().is_some_and(|e| stable_place(defs, site, &e))
        }
        _ => false,
    }
}
