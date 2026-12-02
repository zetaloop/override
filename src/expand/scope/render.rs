use std::fmt;

use hir::{DisplayTarget, HirDisplay, HirWrite, Type};
use hir_def::{ModuleDefId, ModuleId, TraitId, find_path::FindPathConfig};
use ra_ap_syntax::{AstNode, ast, ast::HasGenericArgs};

use super::Db;

pub(super) fn spelling(
    sema: &hir::Semantics<'_, Db>,
    destination: &hir::SemanticsScope<'_>,
    ty: &ast::Type,
) -> Option<String> {
    if ty
        .syntax()
        .descendants()
        .any(|n| ast::InferType::can_cast(n.kind()) || ast::UnderscoreExpr::can_cast(n.kind()))
    {
        return None;
    }
    for p in ty
        .syntax()
        .descendants()
        .filter_map(ast::Path::cast)
        .filter(|p| p.parent_path().is_none())
    {
        let def = sema.resolve_path(&p)?;
        if !matches!(
            def,
            hir::PathResolution::TypeParam(_)
                | hir::PathResolution::ConstParam(_)
                | hir::PathResolution::SelfType(_)
        ) && destination.speculative_resolve(&p) != Some(def)
        {
            return None;
        }
    }
    Some(ty.to_string())
}

pub(super) fn inferred(
    sema: &hir::Semantics<'_, Db>,
    scope: &hir::SemanticsScope<'_>,
    text: &str,
    values: &[ast::Expr],
    library: &str,
) -> Option<String> {
    let edition = scope.module().krate(sema.db).edition(sema.db);
    let ty = crate::fragment::ty(text, edition).ok()?;
    if !ty
        .syntax()
        .descendants()
        .any(|n| ast::UnderscoreExpr::can_cast(n.kind()) || ast::InferType::can_cast(n.kind()))
    {
        return Some(text.to_owned());
    }
    let ast::Type::ArrayType(a) = ty else {
        return None;
    };
    let et = a.ty()?.to_string();
    values.iter().find_map(|expr| {
        if let ast::Expr::FieldExpr(f) = expr {
            let length = field_length(sema, scope, f, library)?;
            return Some(format!("[{et}; {length}]"));
        }
        let ast::Expr::ArrayExpr(e) = expr else {
            return None;
        };
        let (element, len) = match e.kind() {
            ast::ArrayExprKind::ElementList(es) => {
                let mut es = es;
                let f = es.next();
                let len = es.count() + usize::from(f.is_some());
                (f, len.to_string())
            }
            ast::ArrayExprKind::Repeat {
                initializer,
                repeat,
            } => {
                let e = repeat?;
                (
                    initializer,
                    const_expr(sema, scope, e.syntax(), library, &[], &mut Vec::new())?,
                )
            }
        };
        let element = if let Some(e) = element {
            inferred(sema, scope, &et, &[e], library)?
        } else {
            et.clone()
        };
        Some(format!("[{element}; {len}]"))
    })
}

// In a target-independent crate RA can leave a field's array length unevaluated.
fn field_length(
    sema: &hir::Semantics<'_, Db>,
    scope: &hir::SemanticsScope<'_>,
    field: &ast::FieldExpr,
    library: &str,
) -> Option<String> {
    let db = sema.db;
    let declaration = sema.resolve_field(field)?.left()?;
    let array = sema
        .source(declaration)?
        .value
        .syntax()
        .children()
        .find_map(ast::ArrayType::cast)?;
    let length = array.const_arg()?.expr()?;
    let mut args = Vec::new();
    if let ast::Expr::PathExpr(p) = &length
        && let hir::PathResolution::ConstParam(param) = sema.resolve_path(&p.path()?)?
    {
        let mut decl = super::declared_type(sema, &field.expr()?)?;
        let mut aliases = Vec::new();
        loop {
            let path = match decl {
                ast::Type::RefType(r) => {
                    decl = r.ty()?;
                    continue;
                }
                ast::Type::PathType(t) => t.path()?,
                _ => return None,
            };
            let (owner, alias) = match sema.resolve_path(&path)? {
                hir::PathResolution::Def(hir::ModuleDef::TypeAlias(a)) if !aliases.contains(&a) => {
                    (hir::GenericDef::TypeAlias(a), Some(a))
                }
                hir::PathResolution::Def(hir::ModuleDef::Adt(d))
                    if param.parent(db) == hir::GenericDef::Adt(d) =>
                {
                    (param.parent(db), None)
                }
                _ => return None,
            };
            let mut actual = path
                .segment()?
                .generic_arg_list()
                .into_iter()
                .flat_map(|l| l.generic_args())
                .filter(|a| !matches!(a, ast::GenericArg::LifetimeArg(_)));
            for formal in owner
                .params(db)
                .into_iter()
                .filter(|p| !matches!(p, hir::GenericParam::LifetimeParam(_)))
            {
                let arg = actual.next();
                let hir::GenericParam::ConstParam(c) = formal else {
                    continue;
                };
                let n = match arg {
                    Some(ast::GenericArg::ConstArg(a)) => a.expr()?.syntax().clone(),
                    Some(ast::GenericArg::TypeArg(a)) => a.ty()?.syntax().clone(),
                    None => ast::ConstParam::cast(sema.source(c.merge())?.value.syntax().clone())?
                        .default_val()?
                        .expr()?
                        .syntax()
                        .clone(),
                    _ => return None,
                };
                args.push((c, n));
            }
            let Some(alias) = alias else { break };
            aliases.push(alias);
            decl = sema.source(alias)?.value.ty()?;
        }
    }
    const_expr(
        sema,
        scope,
        length.syntax(),
        library,
        &args,
        &mut Vec::new(),
    )
}

fn const_expr(
    sema: &hir::Semantics<'_, Db>,
    scope: &hir::SemanticsScope<'_>,
    expr: &ra_ap_syntax::SyntaxNode,
    library: &str,
    args: &[(hir::ConstParam, ra_ap_syntax::SyntaxNode)],
    visiting: &mut Vec<hir::Const>,
) -> Option<String> {
    let mut text = expr.to_string();
    let offset = expr.text_range().start();
    let mut edits = Vec::new();
    for p in expr
        .descendants()
        .filter_map(ast::Path::cast)
        .filter(|p| p.parent_path().is_none())
    {
        let rendered = const_path(sema, scope, &p, library, args, visiting)?;
        if rendered == p.to_string() {
            continue;
        }
        edits.push((p.syntax().text_range() - offset, rendered));
    }
    for (r, s) in edits.into_iter().rev() {
        text.replace_range(std::ops::Range::<usize>::from(r), &s);
    }
    Some(text)
}

fn const_path(
    sema: &hir::Semantics<'_, Db>,
    scope: &hir::SemanticsScope<'_>,
    p: &ast::Path,
    library: &str,
    args: &[(hir::ConstParam, ra_ap_syntax::SyntaxNode)],
    visiting: &mut Vec<hir::Const>,
) -> Option<String> {
    if let Some(parent) = p.qualifier()
        && let Some(hir::PathResolution::Def(hir::ModuleDef::BuiltinType(primitive))) =
            sema.resolve_path(&parent)
        && scope.speculative_resolve(&parent)
            == Some(hir::PathResolution::Def(hir::ModuleDef::BuiltinType(
                primitive,
            )))
    {
        return Some(p.to_string());
    }
    let def = sema.resolve_path(p)?;
    if let hir::PathResolution::ConstParam(c) = def
        && let Some(i) = args.iter().rposition(|(param, _)| *param == c)
    {
        return const_expr(sema, scope, &args[i].1, library, &args[..i], visiting).map(|s| {
            if matches!(
                args[i].1.kind(),
                ra_ap_syntax::SyntaxKind::LITERAL
                    | ra_ap_syntax::SyntaxKind::PATH_EXPR
                    | ra_ap_syntax::SyntaxKind::PATH_TYPE
                    | ra_ap_syntax::SyntaxKind::BLOCK_EXPR
            ) {
                s
            } else {
                format!("({s})")
            }
        });
    }
    if scope.speculative_resolve(p) == Some(def)
        || matches!(def, hir::PathResolution::ConstParam(_))
    {
        return Some(p.to_string());
    }
    let hir::PathResolution::Def(def) = def else {
        return None;
    };
    let module = scope.module();
    let text = if let Some(path) = module.find_path(sema.db, def, config(sema.db, module.into())) {
        path.display(sema.db, module.krate(sema.db).edition(sema.db))
            .to_string()
    } else {
        let hir::ModuleDef::Const(c) = def else {
            return None;
        };
        if visiting.contains(&c) {
            return None;
        }
        visiting.push(c);
        let body = const_expr(
            sema,
            scope,
            sema.source(c)?.value.body()?.syntax(),
            library,
            &[],
            visiting,
        )?;
        visiting.pop();
        let ty = ty(sema.db, module.into(), &c.ty(sema.db))?;
        format!("{library}::convert::identity::<{ty}>({body})")
    };
    Some(text)
}

pub(super) fn config(db: &Db, module: ModuleId) -> FindPathConfig {
    FindPathConfig {
        prefer_no_std: super::crate_def_map(db, module.krate(db)).is_no_std(),
        prefer_prelude: false,
        prefer_absolute: true,
        allow_unstable: false,
    }
}

pub(super) fn ty<'db>(db: &'db Db, module: ModuleId, ty: &Type<'db>) -> Option<String> {
    let mut text = ty.display_source_code(db, module, false).ok()?;
    let krate = module.krate(db);
    let edition = krate.data(db).edition;
    let syntax = crate::fragment::ty(&text, edition).ok()?;
    let mut bounds = syntax
        .syntax()
        .descendants()
        .filter_map(ast::TypeBound::cast)
        .filter_map(|b| b.ty())
        .filter_map(|t| match t {
            ast::Type::PathType(t) => t.path()?.segment()?.name_ref(),
            _ => None,
        })
        .peekable();
    if bounds.peek().is_none() {
        return Some(text);
    }
    // RA emits bare trait names in bounds but preserves their declaration IDs as display links.
    let mut links = Links(Vec::new());
    ty.display_truncated(db, None, DisplayTarget::from_crate(db, krate))
        .write_to(&mut links)
        .ok()?;
    let mut links = links.0.into_iter();
    let mut edits = Vec::new();
    for name in bounds {
        let trait_ = hir::Trait::from(links.next()?);
        if trait_.name(db).as_str() != crate::resolve::ident(name.text()) {
            return None;
        }
        let path = hir::Module::from(module).find_path(
            db,
            hir::ModuleDef::Trait(trait_),
            config(db, module),
        )?;
        let path = path.display(db, edition).to_string();
        edits.push((
            name.syntax().text_range() - syntax.syntax().text_range().start(),
            path,
        ));
    }
    for (range, path) in edits.into_iter().rev() {
        text.replace_range(std::ops::Range::<usize>::from(range), &path);
    }
    Some(text)
}

struct Links(Vec<TraitId>);

impl fmt::Write for Links {
    fn write_str(&mut self, _: &str) -> fmt::Result {
        Ok(())
    }
}

impl HirWrite for Links {
    fn start_location_link(&mut self, def: ModuleDefId) {
        if let ModuleDefId::TraitId(t) = def {
            self.0.push(t);
        }
    }
}
