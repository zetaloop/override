use super::*;

fn direct_field(function: ast::Fn) -> Option<ast::FieldExpr> {
    let mut expr = ast::Expr::BlockExpr(function.body()?);
    loop {
        expr = match expr {
            ast::Expr::BlockExpr(block) if block.modifier().is_none() => {
                let list = block.stmt_list()?;
                let mut statements = list.statements();
                match (statements.next(), statements.next(), list.tail_expr()) {
                    (None, _, tail) => tail?,
                    (Some(ast::Stmt::ExprStmt(s)), None, None) => {
                        s.expr().filter(|e| matches!(e, ast::Expr::ReturnExpr(_)))?
                    }
                    _ => return None,
                }
            }
            ast::Expr::ParenExpr(p) => p.expr()?,
            ast::Expr::RefExpr(r) => r.expr()?,
            ast::Expr::ReturnExpr(r) => r.expr()?,
            ast::Expr::FieldExpr(field) => {
                let ast::Expr::PathExpr(receiver) = field.expr()? else {
                    return None;
                };
                return (receiver.path()?.as_single_name_ref()?.text() == "self").then_some(field);
            }
            _ => return None,
        };
    }
}

impl CallGraph {
    pub(crate) fn fields(
        &self,
        at: &Location,
        getter: Option<&str>,
        layouts: &[TextRange],
    ) -> Option<(Vec<bool>, Vec<usize>)> {
        use hir::{Adt, ModuleDef, Variant};
        let db: &Db = &self.scope.db;
        self.observe_paths(at, &at.node);
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let root = sema.parse_or_expand(self.scope.file);
            let r = self.scope.positions.model(at.range());
            let variant = |d| match d {
                ModuleDef::Adt(Adt::Struct(s)) => Some(Variant::Struct(s)),
                ModuleDef::Adt(Adt::Union(u)) => Some(Variant::Union(u)),
                ModuleDef::EnumVariant(v) => Some(Variant::EnumVariant(v)),
                _ => None,
            };
            let (v, ty, scope) = if let Some(call) =
                super::super::in_source::<ast::CallExpr>(&sema, &root, r)
            {
                let v = match sema.resolve_expr_as_callable(&call.expr()?)?.kind() {
                    hir::CallableKind::TupleStruct(s) => s.into(),
                    hir::CallableKind::TupleEnumVariant(v) => v.into(),
                    _ => return None,
                };
                (
                    v,
                    sema.type_of_expr(&call.clone().into())?.original,
                    sema.scope(call.syntax())?,
                )
            } else if let Some(rec) = super::super::in_source::<ast::RecordExpr>(&sema, &root, r) {
                (
                    sema.resolve_variant(rec.clone())?,
                    sema.type_of_expr(&rec.clone().into())?.original,
                    sema.scope(rec.syntax())?,
                )
            } else if let Some(p) = super::super::in_source::<ast::Pat>(&sema, &root, r) {
                let path = match &p {
                    ast::Pat::RecordPat(p) => p.path()?,
                    ast::Pat::TupleStructPat(p) => p.path()?,
                    _ => return None,
                };
                let ty = sema.type_of_pat(&p)?.original;
                let v = match sema.resolve_path(&path) {
                    Some(hir::PathResolution::Def(d)) => variant(d),
                    _ => None,
                }
                .or_else(|| variant(ty.strip_references().as_adt()?.into()))?;
                (v, ty, sema.scope(p.syntax())?)
            } else {
                let n = root
                    .covering_element(r)
                    .ancestors()
                    .find(|n| n.text_range() == r && n.kind() == at.node.kind())?;
                let v: Variant = if let Some(s) = ast::Struct::cast(n.clone()) {
                    sema.to_def(&s)?.into()
                } else if let Some(v) = ast::Variant::cast(n.clone()) {
                    sema.to_def(&v)?.into()
                } else {
                    sema.to_def(&ast::Union::cast(n.clone())?)?.into()
                };
                (v, v.adt(db).ty(db), sema.scope(&n)?)
            };
            let matches = layouts
                .iter()
                .map(|&r| {
                    let Some(t) = super::super::at_range::<ast::PathType>(
                        &root,
                        self.scope.positions.model(r),
                    ) else {
                        return false;
                    };
                    self.observe_paths(at, t.syntax());
                    if let Some(d) = t.path().and_then(|p| sema.resolve_path(&p))
                        && let hir::PathResolution::Def(d) = d
                        && let Some(a) = variant(d)
                    {
                        return a == v;
                    }
                    !matches!(v, Variant::EnumVariant(_))
                        && sema.resolve_type(&t.into()).and_then(|t| t.as_adt()) == Some(v.adt(db))
                })
                .collect();
            let mut fields = Vec::new();
            if let Some(name) = getter {
                let owner: base_db::Crate = v.module(db).krate(db).into();
                let i = self.crates.iter().position(|&c| c == owner)?;
                for entry in self.inventory[i].entries.iter().filter(|e| {
                    e.node.kind() == ra_ap_syntax::SyntaxKind::FN
                        && crate::resolve::ident(&e.name) == crate::resolve::ident(name)
                }) {
                    if let Some(imp) = entry
                        .node
                        .parent()
                        .and_then(|p| p.parent())
                        .and_then(ast::Impl::cast)
                    {
                        let mut site = Location::root(entry.node.ancestors().last()?, at.edition);
                        site.krate.clone_from(&self.inventory[i].owner);
                        site.module.clone_from(&entry.module);
                        if let Some(t) = imp.self_ty() {
                            self.observe_paths(&site, t.syntax());
                            if self
                                .files
                                .iter()
                                .find(|(_, (_, n))| n == &site.root)
                                .and_then(|(&id, _)| {
                                    let file = sema.parse(base_db::EditionedFileId::new(
                                        db,
                                        id,
                                        owner.data(db).edition,
                                    ));
                                    let actual = super::super::at_range::<ast::Type>(
                                        file.syntax(),
                                        t.syntax().text_range(),
                                    )?;
                                    sema.resolve_type(&actual)?.as_adt()
                                })
                                .is_some_and(|adt| adt != v.adt(db))
                            {
                                continue;
                            }
                        }
                        for n in entry.node.ancestors() {
                            self.world.active(&site.krate, &n);
                        }
                    }
                }
                ty.iterate_method_candidates(
                    db,
                    &scope,
                    Some(&Name::new_root(crate::resolve::ident(name))),
                    |f| {
                        let field = direct_field(sema.source(f)?.value)?;
                        let field = sema.resolve_field(&field)?.left()?;
                        if field.parent_def(db) == v
                            && let hir::FieldSource::Pos(field) = sema.source(field)?.value
                        {
                            let i = field
                                .syntax()
                                .parent()?
                                .children()
                                .filter_map(ast::TupleField::cast)
                                .position(|f| f == field)?;
                            if !fields.contains(&i) {
                                fields.push(i);
                            }
                        }
                        None::<()>
                    },
                );
            }
            Some((matches, fields))
        })
    }
}
