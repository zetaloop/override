use std::fmt;

use crate::{Result as EditResult, Source, flow::Reference, source::Location, symbol::Namespace};
use base_db::{
    CrateGraphBuilder, CrateOrigin, CrateWorkspaceData, CratesMap, FileChange, FileId, FileSet,
    FileSourceRootInput, FileText, Files, Nonce, SourceDatabase, SourceRoot, SourceRootId,
    SourceRootInput, TargetKind, VfsPath,
};
use hir_def::{
    AssocItemId, DefWithBodyId, Lookup, ModuleDefId,
    expr_store::{
        Body, HygieneId,
        path::Path,
        scope::{ExprScopes, ScopeId},
    },
    hir::{Expr, ExprId},
    item_scope::ImportOrGlob,
    nameres::{block_def_map, crate_def_map},
    resolver::{ResolveValueResult, TypeNs, ValueNs, resolver_for_scope},
    src::{HasChildSource, HasSource},
};
use hir_expand::{
    InFile,
    mod_path::{ModPath, PathKind},
    name::Name,
};
use ra_ap_syntax::{AstNode, SyntaxNode, TextRange, TextSize, ast, ast::HasName};
use salsa::Durability;
use triomphe::Arc;

mod graph;
mod inputs;
mod render;
#[cfg(feature = "build")]
pub(crate) use graph::Model;
pub(crate) use graph::{CallGraph, Session};
#[cfg(feature = "build")]
pub(super) use graph::{File, Unit};

#[salsa::db]
#[derive(Clone, Default)]
pub(crate) struct Db {
    storage: salsa::Storage<Self>,
    files: Arc<Files>,
    crates: Arc<CratesMap>,
    nonce: Nonce,
}

impl fmt::Debug for Db {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Source")
    }
}
#[salsa::db]
impl salsa::Database for Db {}
hir::impl_hir_database!(Db);
#[salsa::db]
impl SourceDatabase for Db {
    fn file_text(&self, id: FileId) -> FileText {
        self.files.file_text(id)
    }
    fn set_file_text(&mut self, id: FileId, text: &str) {
        self.files.clone().set_file_text(self, id, text)
    }
    fn set_file_text_with_durability(&mut self, id: FileId, text: &str, d: Durability) {
        self.files
            .clone()
            .set_file_text_with_durability(self, id, text, d)
    }
    fn source_root(&self, id: SourceRootId) -> SourceRootInput {
        self.files.source_root(id)
    }
    fn set_source_root_with_durability(
        &mut self,
        id: SourceRootId,
        root: Arc<SourceRoot>,
        d: Durability,
    ) {
        self.files
            .clone()
            .set_source_root_with_durability(self, id, root, d)
    }
    fn file_source_root(&self, id: FileId) -> FileSourceRootInput {
        self.files.file_source_root(self, id)
    }
    fn set_file_source_root_with_durability(
        &mut self,
        id: FileId,
        root: SourceRootId,
        d: Durability,
    ) {
        self.files
            .clone()
            .set_file_source_root_with_durability(self, id, root, d)
    }
    fn crates_map(&self) -> Arc<CratesMap> {
        self.crates.clone()
    }
    fn nonce_and_revision(&self) -> (Nonce, salsa::Revision) {
        (
            self.nonce,
            salsa::plumbing::ZalsaDatabase::zalsa(self).current_revision(),
        )
    }
    fn line_column(&self, id: FileId, offset: TextSize) -> Result<(u32, u32), ()> {
        let text = self.file_text(id).text(self);
        let before = text.get(..usize::from(offset)).ok_or(())?;
        Ok((
            before.bytes().filter(|b| *b == b'\n').count() as u32,
            before.rsplit('\n').next().unwrap_or("").chars().count() as u32,
        ))
    }
}

pub(crate) struct Scope {
    original: SyntaxNode,
    positions: inputs::Positions,
    case: Option<std::rc::Rc<crate::condition::Case>>,
    db: graph::Lease,
    owner: Option<DefWithBodyId>,
    file: hir_expand::HirFileId,
    expressions: Vec<(TextRange, ExprId)>,
}

fn definition_source(
    sema: &hir::Semantics<'_, Db>,
    def: hir::ModuleDef,
) -> Option<InFile<SyntaxNode>> {
    Some(match def {
        hir::ModuleDef::Module(m) => m.declaration_source(sema.db)?.map(|m| m.syntax().clone()),
        hir::ModuleDef::Function(f) => sema.source(f)?.map(|f| f.syntax().clone()),
        hir::ModuleDef::Adt(a) => sema.source(a)?.map(|a| a.syntax().clone()),
        hir::ModuleDef::EnumVariant(v) => sema.source(v)?.map(|v| v.syntax().clone()),
        hir::ModuleDef::Trait(t) => sema.source(t)?.map(|t| t.syntax().clone()),
        hir::ModuleDef::TypeAlias(a) => sema.source(a)?.map(|a| a.syntax().clone()),
        hir::ModuleDef::Const(c) => sema.source(c)?.map(|c| c.syntax().clone()),
        hir::ModuleDef::Static(s) => sema.source(s)?.map(|s| s.syntax().clone()),
        hir::ModuleDef::Macro(m) => sema.source(m)?.map(|m| m.syntax().clone()),
        _ => return None,
    })
}

fn at_range<N: AstNode>(root: &SyntaxNode, range: TextRange) -> Option<N> {
    if !root.text_range().contains_range(range) {
        return None;
    }
    ra_ap_syntax::algo::find_node_at_range::<N>(root, range)
        .filter(|n| n.syntax().text_range() == range)
}

fn in_source<N: AstNode>(
    sema: &hir::Semantics<'_, Db>,
    root: &SyntaxNode,
    r: TextRange,
) -> Option<N> {
    if let Some(n) = at_range(root, r) {
        return Some(n);
    }
    if !root.text_range().contains_range(r) {
        return None;
    }
    let token = root.token_at_offset(r.start()).right_biased()?;
    let mut nodes = sema
        .descend_into_macros_exact(token)
        .into_iter()
        .filter_map(|t| {
            t.parent_ancestors().filter_map(N::cast).find(|n| {
                sema.original_range_opt(n.syntax())
                    .is_some_and(|p| p.range == r)
                    || InFile::new(sema.hir_file_for(n.syntax()), n.syntax())
                        .original_file_range_with_macro_call_input(sema.db)
                        .range
                        == r
            })
        });
    let first = nodes.next()?;
    nodes.next().is_none().then_some(first)
}

fn corresponding<N: AstNode>(from: &SyntaxNode, to: &SyntaxNode, range: TextRange) -> Option<N> {
    let tokens = |root: &SyntaxNode| {
        root.descendants_with_tokens()
            .filter_map(|e| e.into_token())
            .filter(|t| !t.kind().is_trivia())
    };
    let mut dest = tokens(to);
    let mut mapped = None::<TextRange>;
    for a in tokens(from) {
        let b = dest.next()?;
        if a.kind() != b.kind() || a.text() != b.text() {
            return None;
        }
        if range.contains_range(a.text_range()) {
            mapped = Some(mapped.map_or(b.text_range(), |r| r.cover(b.text_range())));
        }
    }
    if dest.next().is_some() {
        return None;
    }
    at_range(to, mapped?)
}

fn target_type<'db>(
    sema: &hir::Semantics<'db, Db>,
    root: &SyntaxNode,
    range: TextRange,
) -> Option<hir::Type<'db>> {
    let expr = at_range::<ast::Expr>(root, range)?;
    let ty = sema.type_of_expr(&expr)?.original;
    match expr {
        ast::Expr::ClosureExpr(c) => {
            let ret = ty.as_callable(sema.db)?.return_type();
            if c.async_token().is_some() {
                ret.future_output(sema.db)
            } else {
                Some(ret)
            }
        }
        ast::Expr::BlockExpr(b) if b.async_token().is_some() => ty.future_output(sema.db),
        _ => Some(ty),
    }
}

fn declared_type(sema: &hir::Semantics<'_, Db>, expr: &ast::Expr) -> Option<ast::Type> {
    let db = sema.db;
    match expr {
        ast::Expr::PathExpr(p) => {
            let hir::PathResolution::Local(l) = sema.resolve_path(&p.path()?)? else {
                return None;
            };
            let parent = l.primary_source(db).as_ident_pat()?.syntax().parent()?;
            if let Some(p) = ast::Param::cast(parent.clone()) {
                p.ty()
            } else {
                let local = ast::LetStmt::cast(parent)?;
                local
                    .ty()
                    .or_else(|| declared_type(sema, &local.initializer()?))
            }
        }
        ast::Expr::ParenExpr(p) => declared_type(sema, &p.expr()?),
        ast::Expr::FieldExpr(f) => sema
            .source(sema.resolve_field(f)?.left()?)?
            .value
            .syntax()
            .children()
            .find_map(ast::Type::cast),
        ast::Expr::CallExpr(c) => sema
            .resolve_expr_as_callable(&c.expr()?)?
            .as_function()
            .and_then(|f| sema.source(f)?.value.ret_type()?.ty()),
        ast::Expr::MethodCallExpr(c) => sema
            .resolve_method_call(c)
            .and_then(|f| sema.source(f)?.value.ret_type()?.ty()),
        _ => None,
    }
}

impl Scope {
    pub fn new(source: &Source, owner: &Location) -> EditResult<Option<Self>> {
        Ok(CallGraph::for_source(source, owner)?.map(|g| g.scope))
    }

    pub(crate) fn implements(
        &self,
        actual: TextRange,
        expected: &ast::Path,
        edition: ra_ap_syntax::Edition,
    ) -> Option<bool> {
        let db: &Db = &self.db;
        let sema = hir::Semantics::new(db);
        let syntax = sema.parse_or_expand(self.file);
        let path = at_range::<ast::PathType>(&syntax, self.positions.model(actual))?.path()?;
        let actual = sema.resolve_trait(&path)?;
        let scope = sema.scope(path.syntax())?;
        let expected = ModPath::from_src(db, expected.clone(), &mut |_| {
            span::SyntaxContext::root(edition)
        })?;
        scope.resolve_mod_path(&expected).find_map(|d| match d {
            hir::ItemInNs::Types(hir::ModuleDef::Trait(t)) => Some(t == actual),
            _ => None,
        })
    }

    pub(crate) fn same_bound(&self, left: TextRange, right: TextRange) -> Option<bool> {
        use ast::HasGenericArgs;
        let db: &Db = &self.db;
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(self.file);
            let path = |r| at_range::<ast::PathType>(&tree, self.positions.model(r))?.path();
            let a = path(left)?;
            let b = path(right)?;
            if sema.resolve_trait(&a)? != sema.resolve_trait(&b)? {
                return Some(false);
            }
            let args = |p: &ast::Path| {
                Some(
                    p.segment()?
                        .generic_arg_list()
                        .into_iter()
                        .flat_map(|l| l.generic_args())
                        .collect::<Vec<_>>(),
                )
            };
            let lhs = args(&a)?;
            let rhs = args(&b)?;
            let imp = a.syntax().ancestors().find_map(ast::Impl::cast)?;
            let reference = sema.to_def(&imp)?.trait_ref(db)?;
            for (i, r) in rhs.iter().enumerate() {
                match r {
                    ast::GenericArg::TypeArg(r) => {
                        let x = reference.get_type_argument(i + 1)?;
                        let y = sema.resolve_type(&r.ty()?)?;
                        if x.contains_unknown() || y.contains_unknown() {
                            return None;
                        }
                        if x != y && !x.could_unify_with_deeply(db, &y) {
                            return Some(false);
                        }
                    }
                    _ if lhs.get(i).is_some_and(|l| {
                        crate::fragment::spelling(l.syntax())
                            == crate::fragment::spelling(r.syntax())
                    }) => {}
                    _ => return None,
                }
            }
            Some(true)
        })
    }

    pub(crate) fn equivalent(&self, query: TextRange) -> Option<bool> {
        use ast::HasGenericArgs;
        use hir::PathResolution;
        let db: &Db = &self.db;
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let syntax = sema.parse_or_expand(self.file);
            let r = self.positions.model(query);
            let tuples = if let Some(pair) = at_range::<ast::TupleType>(&syntax, r) {
                vec![pair]
            } else {
                let token = syntax.token_at_offset(r.start()).right_biased()?;
                sema.descend_into_macros_exact(token)
                    .into_iter()
                    .filter_map(|t| t.parent_ancestors().find_map(ast::TupleType::cast))
                    .collect()
            };
            let mut answers = Vec::new();
            for pair in tuples {
                let mut fields = pair.fields();
                let a = fields.next()?;
                let b = fields.next()?;
                {
                    let l = sema.resolve_type(&a)?;
                    let r = sema.resolve_type(&b)?;
                    if l.contains_unknown() || r.contains_unknown() {
                        let (Some(left), Some(right)) = (l.as_adt(), r.as_adt()) else {
                            return None;
                        };
                        if left != right {
                            answers.push(false);
                            continue;
                        }
                        let generic = sema
                            .source(left)?
                            .value
                            .syntax()
                            .children()
                            .find_map(ast::GenericParamList::cast)?;
                        let arguments = |t: ast::Type| {
                            let ast::Type::PathType(p) = t else {
                                return None;
                            };
                            let path = p.path()?;
                            if !matches!(sema.resolve_path(&path), Some(PathResolution::Def(hir::ModuleDef::Adt(d))) if d==left)
                            {
                                return None;
                            }
                            let mut supplied = path
                                .segment()?
                                .generic_arg_list()
                                .into_iter()
                                .flat_map(|l| l.generic_args())
                                .peekable();
                            let mut constants = Vec::new();
                            for param in generic.generic_params() {
                                match param {
                                    ast::GenericParam::LifetimeParam(_) => {
                                        supplied.next_if(|a| {
                                            matches!(a, ast::GenericArg::LifetimeArg(_))
                                        });
                                    }
                                    ast::GenericParam::TypeParam(_) => {
                                        supplied
                                            .next_if(|a| matches!(a, ast::GenericArg::TypeArg(_)));
                                    }
                                    ast::GenericParam::ConstParam(c) => {
                                        let value = match supplied.next() {
                                            Some(ast::GenericArg::ConstArg(a)) => a,
                                            Some(_) => return None,
                                            None => c.default_val()?,
                                        };
                                        let ast::Expr::Literal(l) = value.expr()? else {
                                            return None;
                                        };
                                        let ast::LiteralKind::IntNumber(n) = l.kind() else {
                                            return None;
                                        };
                                        constants.push(n.value().ok()?);
                                    }
                                }
                            }
                            (!constants.is_empty() && supplied.next().is_none())
                                .then_some(constants)
                        };
                        let (mut aa, mut ba) = (l.type_arguments(), r.type_arguments());
                        let mut same = true;
                        for (l, r) in aa.by_ref().zip(ba.by_ref()) {
                            if l.contains_unknown() || r.contains_unknown() {
                                return None;
                            }
                            same &= l == r || l.could_unify_with_deeply(db, &r);
                        }
                        answers.push(same && arguments(a)? == arguments(b)?);
                    } else {
                        answers.push(l == r || l.could_unify_with_deeply(db, &r));
                    }
                }
            }
            let first = *answers.first()?;
            answers.iter().all(|&v| v == first).then_some(first)
        })
    }

    pub(crate) fn in_view<N: AstNode, T>(
        &self,
        macros: &super::Macros,
        view: usize,
        node: &N,
        query: impl FnOnce(&hir::Semantics<'_, Db>, N) -> Option<T>,
    ) -> Option<T> {
        let db: &Db = &self.db;
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let mut root = sema.parse_or_expand(self.file);
            let mut from = None;
            let chain = std::iter::successors(view.checked_sub(1), |i| {
                macros.views[*i].parent.checked_sub(1)
            })
            .collect::<Vec<_>>();
            for index in chain.into_iter().rev() {
                let v = &macros.views[index];
                let range = v.site.node.text_range();
                let call = if let Some(from) = from {
                    corresponding(from, &root, range)?
                } else {
                    at_range(&root, self.positions.model(v.site.range()))?
                };
                root = sema.expand_macro_call(&call)?.value;
                from = Some(&v.expansion.root);
            }
            let actual = if let Some(from) = from {
                corresponding(from, &root, node.syntax().text_range())?
            } else {
                at_range(&root, self.positions.model(node.syntax().text_range()))?
            };
            query(&sema, actual)
        })
    }

    fn destination<'db>(&self, sema: &hir::Semantics<'db, Db>) -> Option<hir::SemanticsScope<'db>> {
        let DefWithBodyId::FunctionId(f) = self.owner? else {
            return None;
        };
        sema.scope(sema.source(hir::Function::from(f))?.value.syntax())
    }

    pub fn exit_type(
        &self,
        target: &Location,
        operands: impl Iterator<Item = Option<TextRange>>,
        parameter: Option<&str>,
        declared: Option<&ast::Type>,
        library: &str,
    ) -> Option<String> {
        use hir_def::HasModule;
        let db: &Db = &self.db;
        let result = hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let root = sema.parse_or_expand(self.file);
            let owner = self.owner?;
            let module = owner.module(db);
            let mut ty = target_type(&sema, &root, self.positions.model(target.range()))?;
            let values = operands
                .map(|r| in_source::<ast::Expr>(&sema, &root, self.positions.model(r?)))
                .collect::<Option<Vec<_>>>()
                .unwrap_or_default();
            // Unsizing and other coercions depend on language items from core.
            if ty.as_builtin().is_none() && self.case.as_ref().is_some_and(|c| !c.request_types()) {
                return None;
            }
            let scope = self.destination(&sema)?;
            if let Some(t) = declared.and_then(|t| {
                at_range::<ast::Type>(&root, self.positions.model(t.syntax().text_range()))
            }) && sema.resolve_type(&t).as_ref() == Some(&ty)
                && let Some(text) = render::spelling(&sema, &scope, &t)
            {
                return Some(text);
            }
            let mut types = values
                .iter()
                .map(|e| sema.type_of_expr(e).map(|t| t.original));
            if let Some(first) = types.next().flatten()
                && types.all(|other| other.as_ref() == Some(&first))
                && (first == ty
                    || first
                        .as_reference()
                        .zip(ty.as_reference())
                        .is_some_and(|(a, b)| a == b))
            {
                if let Some(text) = parameter {
                    return Some(text.into());
                }
                ty = first;
            }
            let mut spellings = values.iter().map(|e| {
                let t = declared_type(&sema, e)?;
                (sema.resolve_type(&t)? == ty).then(|| render::spelling(&sema, &scope, &t))?
            });
            if let Some(text) = spellings.next().flatten()
                && spellings.all(|s| s.as_ref() == Some(&text))
            {
                return Some(text);
            }
            let text = render::ty(db, module, &ty)?;
            render::inferred(&sema, &scope, &text, &values, library)
        });
        if result.is_none()
            && let Some(c) = &self.case
        {
            c.request_types();
        }
        result
    }

    pub(crate) fn container(
        &self,
        target: &Location,
        declared: Option<&ast::Type>,
        library: &str,
    ) -> Option<crate::flow::Container> {
        use crate::flow::Container;
        use ast::HasGenericArgs;
        use hir_def::HasModule;
        let db: &Db = &self.db;
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let syntax = sema.parse_or_expand(self.file);
            let ty = if let Some(ty) = declared {
                sema.resolve_type(&at_range(
                    &syntax,
                    self.positions.model(ty.syntax().text_range()),
                )?)?
            } else {
                target_type(&sema, &syntax, self.positions.model(target.range()))?
            };
            let actual = ty.as_adt()?.as_enum()?;
            let module = self.owner?.module(db);
            let lang = hir_def::lang_item::lang_items(db, module.krate(db));
            let parent = |id: Option<hir_def::EnumVariantId>| {
                Some(hir::EnumVariant::from(id?).parent_enum(db))
            };
            let argument = |i| {
                if let Some(ast::Type::PathType(p)) = declared
                    && let Some(path) = p.path()
                    && let Some(actual_path) =
                        at_range(&syntax, self.positions.model(path.syntax().text_range()))
                    && sema.resolve_path(&actual_path)
                        == Some(hir::PathResolution::Def(actual.into()))
                    && let Some(arg) = path.segment()?.generic_arg_list()?.generic_args().nth(i)
                    && let ast::GenericArg::TypeArg(arg) = arg
                    && let Some(t) = at_range::<ast::Type>(
                        &syntax,
                        self.positions.model(arg.ty()?.syntax().text_range()),
                    )
                    && let Some(text) = render::spelling(&sema, &self.destination(&sema)?, &t)
                {
                    return Some(text);
                }
                let t = ty.type_arguments().nth(i)?;
                if t.contains_unknown() {
                    return None;
                }
                let text = render::ty(db, module, &t)?;
                Some(
                    if let Some(tail) = text
                        .strip_prefix("::core::")
                        .or_else(|| text.strip_prefix("core::"))
                    {
                        format!("{library}::{tail}")
                    } else {
                        text
                    },
                )
            };
            if lang.Option.map(hir::Enum::from) == Some(actual) {
                Some(Container::Option)
            } else if parent(lang.ResultErr) == Some(actual) {
                Some(Container::Result(argument(1)?))
            } else if parent(lang.ControlFlowBreak) == Some(actual) {
                Some(Container::ControlFlow(argument(0)?))
            } else {
                None
            }
        })
    }

    pub(crate) fn residual(
        &self,
        macros: &super::Macros,
        view: usize,
        expr: &ast::Expr,
        container: &crate::flow::Container,
    ) -> bool {
        use ast::HasGenericArgs;
        use hir_def::HasModule;
        self.in_view(macros, view, expr, |sema, mut e| {
            loop {
                e = match e {
                    ast::Expr::ParenExpr(p) => p.expr()?,
                    ast::Expr::BlockExpr(b) if b.modifier().is_none() => {
                        b.stmt_list()?.tail_expr()?
                    }
                    _ => break,
                }
            }
            let p = match e {
                ast::Expr::CallExpr(c) => match c.expr()? {
                    ast::Expr::PathExpr(p) => p.path()?,
                    _ => return None,
                },
                ast::Expr::PathExpr(p) => p.path()?,
                _ => return None,
            };
            if p.segments()
                .any(|s| s.generic_arg_list().is_some() || s.type_anchor().is_some())
            {
                return Some(false);
            }
            if let Some(q) = p.qualifier()
                && !matches!(
                    sema.resolve_path(&q),
                    Some(hir::PathResolution::Def(
                        hir::ModuleDef::Module(_) | hir::ModuleDef::Adt(_)
                    ))
                )
            {
                return Some(false);
            }
            let hir::PathResolution::Def(hir::ModuleDef::EnumVariant(v)) = sema.resolve_path(&p)?
            else {
                return Some(false);
            };
            let db = sema.db;
            let lang = hir_def::lang_item::lang_items(db, self.owner?.module(db).krate(db));
            let residual = match container {
                crate::flow::Container::Result(_) => lang.ResultErr,
                crate::flow::Container::Option => lang.OptionNone,
                crate::flow::Container::ControlFlow(_) => lang.ControlFlowBreak,
            };
            Some(residual.map(hir::EnumVariant::from) == Some(v))
        }) == Some(true)
    }

    fn in_file(
        db: graph::Lease,
        krate: base_db::Crate,
        caller: base_db::EditionedFileId,
        owner: &Location,
        case: Option<std::rc::Rc<crate::condition::Case>>,
        positions: inputs::Positions,
    ) -> Option<Self> {
        use hir_def::HasModule;
        if !ast::Fn::can_cast(owner.node.kind()) {
            return Some(Self {
                original: owner.file_root().clone(),
                positions,
                case,
                db,
                owner: None,
                file: caller.into(),
                expressions: Vec::new(),
            });
        }
        let mut modules = crate_def_map(&*db, krate)
            .modules()
            .map(|(_, m)| m)
            .collect::<Vec<_>>();
        while let Some(m) = modules.pop() {
            let mut functions = Vec::new();
            let mut associated = |items: &[(Name, AssocItemId)]| {
                functions.extend(items.iter().filter_map(|(_, a)| {
                    if let AssocItemId::FunctionId(f) = a {
                        Some(*f)
                    } else {
                        None
                    }
                }))
            };
            for i in m.scope.impls() {
                associated(&i.impl_items(&*db).items)
            }
            for t in m.scope.declarations() {
                if let ModuleDefId::TraitId(t) = t {
                    associated(&t.trait_items(&*db).items)
                }
            }
            functions.extend(m.scope.declarations().filter_map(|d| {
                if let ModuleDefId::FunctionId(f) = d {
                    Some(f)
                } else {
                    None
                }
            }));
            for f in functions {
                let loc = f.lookup(&*db).source(&*db);
                if loc.file_id.original_file_respecting_includes(&*db) == caller {
                    if case.as_ref().is_some_and(|c| c.has_cargo_site())
                        && module_path(&db, f.module(&*db)) != crate::resolve::module_path(owner)
                    {
                        continue;
                    }
                    let range = loc
                        .as_ref()
                        .map(|f| f.syntax())
                        .original_file_range_with_macro_call_input(&*db)
                        .range;
                    let selected = positions.model(owner.range());
                    if range != selected {
                        if range.contains_range(selected) {
                            modules.extend(
                                Body::of(&*db, f.into())
                                    .blocks(&*db)
                                    .flat_map(|(_, map)| map.modules().map(|(_, m)| m)),
                            );
                        }
                        continue;
                    }
                    let original = owner.file_root().clone();
                    let owner = f.into();
                    let (body, map) = Body::with_source_map(&*db, owner);
                    let expressions = body
                        .exprs()
                        .filter_map(|(id, _)| {
                            let src = map.expr_syntax(id).ok()?;
                            let node = src.value.to_node(&src.file_id.parse_or_expand(&*db));
                            let r = InFile::new(src.file_id, node.syntax())
                                .original_file_range_with_macro_call_input(&*db);
                            Some((r.range, id))
                        })
                        .collect();
                    return Some(Self {
                        original,
                        positions,
                        case,
                        db,
                        owner: Some(owner),
                        file: loc.file_id,
                        expressions,
                    });
                }
            }
        }
        None
    }

    fn source_call(&self, call: &ast::MacroCall) -> Option<ast::MacroCall> {
        if self.positions.is_empty() {
            return Some(call.clone());
        }
        let db: &Db = &self.db;
        at_range(
            &self
                .file
                .original_file_respecting_includes(db)
                .parse(db)
                .syntax_node(),
            self.positions.model(call.syntax().text_range()),
        )
    }

    fn call_id(&self, call: &ast::MacroCall) -> Option<hir_expand::MacroCallId> {
        let db: &Db = &self.db;
        let (_, map) = Body::with_source_map(db, self.owner?);
        if self.file.file_id().is_some() {
            return map.expansion(InFile::new(self.file, call));
        }
        let file = self.file.original_file_respecting_includes(db);
        map.expansions().find_map(|(ast, id)| {
            let node = ast.value.to_node(&ast.file_id.parse_or_expand(db));
            let origin = InFile::new(ast.file_id, node.syntax())
                .original_file_range_with_macro_call_input(db);
            (origin.file_id == file && origin.range == call.syntax().text_range()).then_some(*id)
        })
    }

    pub fn names_at(
        &self,
        ranges: impl Iterator<Item = TextRange>,
        names: &mut std::collections::HashSet<String>,
    ) {
        let Some(owner) = self.owner else {
            return;
        };
        let mut seen = std::collections::HashSet::new();
        let name = Name::new_root("");
        for scope in ranges
            .map(|r| {
                self.context(self.positions.model(r), &name)
                    .and_then(|(s, _)| s)
            })
            .filter(|s| seen.insert(*s))
        {
            let db: &Db = &self.db;
            names.extend(
                resolver_for_scope(db, owner, scope)
                    .names_in_scope(db)
                    .into_keys()
                    .map(|n| n.as_str().to_owned()),
            );
        }
    }

    pub(crate) fn method_import(
        &self,
        macros: &super::Macros,
        view: usize,
        call: &ast::MethodCallExpr,
        at: TextRange,
        explicit: Option<&crate::resolve::method::Target>,
    ) -> Option<Option<(String, Reference)>> {
        use hir::AsAssocItem;
        let name = call.name_ref()?;
        let tr = self.in_view(macros, view, call, |sema, c| {
            if let Some(bound) = explicit {
                return Some(match &bound.trait_ {
                    Some(p) => match sema.scope(c.syntax())?.speculative_resolve(p)? {
                        hir::PathResolution::Def(hir::ModuleDef::Trait(t)) => Some(t),
                        _ => return None,
                    },
                    None => None,
                });
            }
            Some(
                sema.resolve_method_call(&c)?
                    .as_assoc_item(sema.db)?
                    .container_or_implemented_trait(sema.db),
            )
        })?;
        let Some(tr) = tr else { return Some(None) };
        self.trait_import(tr, at, name.text())
    }

    fn trait_import(
        &self,
        tr: hir::Trait,
        at: TextRange,
        name: &str,
    ) -> Option<Option<(String, Reference)>> {
        use hir_def::resolver::HasResolver;
        let db: &Db = &self.db;
        let id = hir_def::TraitId::from(tr);
        let owner = self.owner?;
        if owner.resolver(db).traits_in_scope(db).contains(&id) {
            return Some(None);
        }
        let scope = self
            .context(self.positions.model(at), &Name::new_root(name))?
            .0;
        let scopes = ExprScopes::of(db, owner);
        for block in scopes.scope_chain(scope).filter_map(|s| scopes.block(s)) {
            let map = block_def_map(db, block);
            let items = &map[map.root_module_id()].scope;
            let import = items
                .imports()
                .find(|&i| items.fully_resolve_import(db, i).take_types() == Some(id.into()))
                .map(ImportOrGlob::Import)
                .or_else(|| {
                    items
                        .types()
                        .find(|(_, v)| v.def == id.into())?
                        .1
                        .import?
                        .import_or_glob()
                });
            if let Some(import) = import {
                return Some(Some((
                    tr.name(db).as_str().into(),
                    self.import_reference(import)?,
                )));
            }
        }
        let sema = hir::Semantics::new(db);
        let syntax = sema.parse_or_expand(self.file);
        let caller_pos = self.positions.model(at);
        if !syntax.text_range().contains_range(caller_pos) {
            return None;
        }
        let source = self.file.file_id()?;
        let (_, map) = Body::with_source_map(db, owner);
        let blocks = syntax
            .covering_element(caller_pos)
            .ancestors()
            .filter_map(ast::StmtList::cast);
        for block in blocks {
            let mut lists = vec![(self.file, block.syntax().clone())];
            for (_, id) in map.expansions() {
                let f = hir_expand::HirFileId::from(*id);
                if let Some(origin) = f.original_call_node(db)
                    && origin.file_id == source
                    && block
                        .syntax()
                        .children()
                        .filter_map(crate::symbol::statement_macro)
                        .any(|m| m.syntax() == &origin.value)
                {
                    lists.push((f, sema.parse_or_expand(f)));
                }
            }
            for (file, list) in lists {
                for tree in list
                    .children()
                    .filter_map(ast::Use::cast)
                    .flat_map(|u| u.syntax().descendants().filter_map(ast::UseTree::cast))
                {
                    if tree.rename().and_then(|r| r.underscore_token()).is_none() {
                        continue;
                    }
                    let path = tree.path()?;
                    if hir::attach_db(db, || sema.resolve_path(&path))
                        == Some(hir::PathResolution::Def(hir::ModuleDef::Trait(tr)))
                    {
                        let origin = file
                            .original_call_node(db)
                            .and_then(|n| self.positions.source(n.value.text_range()));
                        let tree = if origin.is_some() {
                            tree
                        } else {
                            at_range(
                                &self.original,
                                self.positions.source(tree.syntax().text_range())?,
                            )?
                        };
                        return Some(Some((
                            tr.name(db).as_str().into(),
                            Reference {
                                import: Some(tree),
                                expansion: origin,
                            },
                        )));
                    }
                }
            }
        }
        Some(None)
    }

    fn import_reference(&self, import: ImportOrGlob) -> Option<Reference> {
        let db: &Db = &self.db;
        let (u, i) = match import {
            ImportOrGlob::Import(i) => (i.use_, i.idx),
            ImportOrGlob::Glob(i) => (i.use_, i.idx),
        };
        let src = u.child_source(db);
        self.import_source(src.file_id, src.value[i].clone())
    }

    fn import_source(
        &self,
        file: hir_expand::HirFileId,
        mut tree: ast::UseTree,
    ) -> Option<Reference> {
        let db: &Db = &self.db;
        if file.original_file_respecting_includes(db)
            != self.file.original_file_respecting_includes(db)
        {
            return None;
        }
        if !self.positions.is_empty() && file.file_id() == self.file.file_id() {
            tree = at_range(
                &self.original,
                self.positions.source(tree.syntax().text_range())?,
            )?;
        }
        Some(Reference {
            import: Some(tree),
            expansion: file
                .original_call_node(db)
                .and_then(|n| self.positions.source(n.value.text_range())),
        })
    }

    fn context(&self, at: TextRange, name: &Name) -> Option<(Option<ScopeId>, HygieneId)> {
        let db: &Db = &self.db;
        let body = Body::of(db, self.owner?);
        let scopes = ExprScopes::of(db, self.owner?);
        let (id, _, exact) = self
            .expressions
            .iter()
            .filter_map(|&(r, id)| {
                if !r.contains_range(at) {
                    return None;
                }
                let exact = match &body[id] {
                    Expr::Path(p) => p
                        .mod_path()
                        .is_some_and(|p| p.segments() == std::slice::from_ref(name)),
                    _ => false,
                };
                Some((id, r.len(), exact))
            })
            .min_by_key(|(_, len, exact)| (!exact, *len))?;
        let scope = scopes.scope_for(id);
        let hygiene = if exact {
            body.expr_path_hygiene(id)
        } else {
            HygieneId::ROOT
        };
        Some((scope, hygiene))
    }

    pub fn block_call(
        source: &Source,
        caller: &Location,
        at: TextRange,
        name: &str,
        helper: TextRange,
        calls: &[Location],
    ) -> EditResult<Option<(&'static str, TextRange)>> {
        let scope = Self::new(source, caller)?.ok_or_else(|| {
            format!("cannot resolve `{name}` in the enclosing function after macro expansion")
        })?;
        let original_at = at;
        let at = scope.positions.model(at);
        let helper = scope.positions.model(helper);
        scope.observe(at, name, false);
        let db: &Db = &scope.db;
        let (_, map) = Body::with_source_map(
            db,
            scope.owner.ok_or("block macro has no enclosing function")?,
        );
        let file = scope.file;
        let mut macros = super::Macros::default();
        for site in calls {
            let call = ast::MacroCall::cast(site.node.clone()).unwrap();
            let mut pending = vec![InFile::new(
                file,
                scope
                    .source_call(&call)
                    .ok_or("missing block macro in source model")?,
            )];
            while let Some(call) = pending.pop() {
                if let Some(id) = map.expansion(call.as_ref()) {
                    let file = hir_expand::HirFileId::from(id);
                    pending.extend(
                        file.parse_or_expand(db)
                            .children()
                            .filter_map(crate::symbol::statement_macro)
                            .map(|m| InFile::new(file, m)),
                    );
                } else if macros.exposes_declarations(source, 0, site, &call.value)? {
                    let pos = site.range();
                    return Err(format!(
                        "cannot resolve `{}` at {pos:?} for block-local function `{name}`",
                        call.value
                    )
                    .into());
                }
            }
        }
        let symbol = Name::new_root(name.trim_start_matches("r#"));
        let (s, hygiene) = scope
            .context(at, &symbol)
            .ok_or("block-local call has no scope")?;
        let resolver = resolver_for_scope(
            db,
            scope.owner.ok_or("block macro has no enclosing function")?,
            s,
        );
        let Some(ResolveValueResult::ValueNs(resolved)) =
            resolver.resolve_path_in_value_ns(db, &name_path(symbol), hygiene)
        else {
            return Err(format!(
                "cannot resolve block-local call to `{name}` after macro expansion"
            )
            .into());
        };
        if let ValueNs::LocalBinding(b) = resolved {
            return Ok(Some((
                "binding",
                scope
                    .binding_range(b)
                    .ok_or("local binding has no source position")?,
            )));
        }
        if let ValueNs::FunctionId(f) = resolved {
            let src = f.lookup(db).source(db);
            if src
                .file_id
                .file_id()
                .is_some_and(|id| Some(id) == scope.file.file_id())
                && src.value.syntax().text_range() == helper
            {
                return Ok(None);
            }
        }
        if let Some((
            Reference {
                import: Some(tree),
                expansion,
            },
            _,
        )) = scope.reference(original_at, name, Namespace::Value)
        {
            return Ok(Some((
                "import",
                expansion.unwrap_or_else(|| tree.syntax().text_range()),
            )));
        }
        let decl = match resolved {
            ValueNs::FunctionId(f) => f.lookup(db).source(db).map(|n| n.syntax().clone()),
            ValueNs::ConstId(c) => c.lookup(db).source(db).map(|n| n.syntax().clone()),
            ValueNs::StaticId(s) => s.lookup(db).source(db).map(|n| n.syntax().clone()),
            ValueNs::StructId(s) => s.lookup(db).source(db).map(|n| n.syntax().clone()),
            _ => {
                return Err(format!(
                    "`{name}` does not resolve to the extracted block-local function"
                )
                .into());
            }
        };
        let range = decl
            .file_id
            .original_call_node(db)
            .map_or_else(|| decl.value.text_range(), |s| s.value.text_range());
        let range = if decl.file_id.original_file_respecting_includes(db)
            == scope.file.original_file_respecting_includes(db)
        {
            scope.positions.source(range)
        } else {
            Some(range)
        };
        Ok(range.map(|r| ("declaration", r)))
    }

    pub(crate) fn outputs<'a>(
        source: &Source,
        region: &Location,
        names: impl Iterator<Item = &'a str>,
    ) -> EditResult<()> {
        // A point between two statements has no HIR expression scope of its own.
        let end = region.range().end();
        let mut uses = String::from(";(");
        let mut references = Vec::new();
        for name in names {
            let start = end + TextSize::of(uses.as_str());
            references.push((name, TextRange::at(start, TextSize::of(name))));
            uses.push_str(name);
            uses.push(',');
        }
        uses.push_str(");");
        let mut text = source.to_string();
        text.insert_str(usize::from(end), &uses);
        let mut model = source.clone();
        model.root = ra_ap_syntax::SourceFile::parse(&text, source.edition).syntax_node();
        let site = model
            .root
            .token_at_offset(end)
            .right_biased()
            .and_then(|t| t.parent())
            .ok_or("output bindings have no enclosing continuation")?;
        let scope = Scope::new(&model, &region.at(site))?;
        for (name, range) in references {
            let decl = scope
                .as_ref()
                .and_then(|s| s.local_declaration(range, name))
                .ok_or_else(|| {
                    format!("declaration of binding `{name}` is unavailable or ambiguous")
                })?;
            if !region.range().contains_range(decl) {
                return Err(
                    format!("output `{name}` is declared outside the selected region").into(),
                );
            }
        }
        Ok(())
    }

    pub(crate) fn local_declaration(&self, range: TextRange, name: &str) -> Option<TextRange> {
        let db: &Db = &self.db;
        let name = Name::new_root(crate::resolve::ident(name));
        let (scope, hygiene) = self.context(self.positions.model(range), &name)?;
        let resolver = resolver_for_scope(db, self.owner?, scope);
        let ResolveValueResult::ValueNs(ValueNs::LocalBinding(b)) =
            resolver.resolve_path_in_value_ns(db, &name_path(name), hygiene)?
        else {
            return None;
        };
        self.binding_range(b)
    }

    fn binding_range(&self, binding: hir_def::hir::BindingId) -> Option<TextRange> {
        let db: &Db = &self.db;
        let (_, map) = Body::with_source_map(db, self.owner?);
        let pat = map
            .patterns_for_binding(binding)
            .iter()
            .find_map(|&p| map.pat_syntax(p).ok())?;
        let node = pat.value.to_node(&pat.file_id.parse_or_expand(db));
        let r =
            InFile::new(pat.file_id, node.syntax()).original_file_range_with_macro_call_input(db);
        self.positions.source(r.range)
    }
    pub(crate) fn unresolved_method(
        &self,
        call: &ast::MethodCallExpr,
        at: TextRange,
        bound: Option<&crate::resolve::method::Target>,
        lost: impl Fn(TextRange) -> bool,
    ) -> EditResult<Option<(String, Reference)>> {
        use hir_def::{nameres::diagnostics::DefDiagnosticKind, resolver::HasResolver};
        let db: &Db = &self.db;
        let Some(owner) = self.owner else {
            return Ok(None);
        };
        let name = call.name_ref().ok_or("method has no name")?;
        let (scope, _) = self
            .context(self.positions.model(at), &Name::new_root(name.text()))
            .unwrap_or((None, HygieneId::ROOT));
        let fail = |path: &str| {
            format!(
                "cannot resolve `{call}` with local import `{path}`; supply its declarations or bind the method"
            )
        };
        let resolver = resolver_for_scope(db, owner, scope);
        if bound.is_none() {
            let destination = owner.resolver(db).traits_in_scope(db);
            for &id in resolver.traits_in_scope(db).difference(&destination) {
                let tr = hir::Trait::from(id);
                if tr
                    .all_supertraits(db)
                    .into_iter()
                    .flat_map(|t| t.items(db))
                    .filter_map(|i| i.as_function())
                    .any(|f| f.name(db).as_str() == crate::resolve::ident(name.text()))
                    && let Some(Some((_, r))) = self.trait_import(tr, at, name.text())
                    && let Some(tree) = r.import
                    && lost(r.expansion.unwrap_or_else(|| tree.syntax().text_range()))
                {
                    return Err(fail(&crate::resolve::import_path(&tree)).into());
                }
            }
        }
        let explicit = bound
            .and_then(|b| b.trait_.as_ref())
            .map(crate::resolve::path_name);
        let scopes = ExprScopes::of(db, owner);
        for block in scopes.scope_chain(scope).filter_map(|s| scopes.block(s)) {
            let map = block_def_map(db, block);
            for d in map.diagnostics() {
                let DefDiagnosticKind::UnresolvedImport { id, index } = d.kind else {
                    continue;
                };
                if d.in_module != map.root_module_id() {
                    continue;
                }
                let tree = hir_def::src::use_tree_to_ast(db, id, index);
                let Some(r) = self.import_source(id.file_id, tree.clone()) else {
                    continue;
                };
                if !lost(
                    r.expansion
                        .unwrap_or_else(|| r.import.as_ref().unwrap().syntax().text_range()),
                ) {
                    continue;
                }
                let path = crate::resolve::import_path(&tree);
                if let Some(p) = &explicit {
                    let glob = tree.star_token().is_some();
                    let alias = tree.rename().and_then(|v| v.name());
                    let member = if glob {
                        p.strip_prefix(&format!("{path}::"))
                            .filter(|s| !s.contains("::"))
                    } else {
                        (p == &path || alias.as_ref().is_some_and(|n| n.text() == p))
                            .then_some(path.rsplit("::").next().unwrap())
                    };
                    if let Some(member) = member {
                        return Ok(Some((member.into(), r)));
                    }
                } else if bound.is_none() {
                    return Err(fail(&path).into());
                }
            }
        }
        Ok(None)
    }
    pub(crate) fn reference(
        &self,
        at: TextRange,
        head: &str,
        ns: Namespace,
    ) -> Option<(Reference, bool)> {
        let db: &Db = &self.db;
        let at = self.positions.model(at);
        self.observe(at, head, false);
        let name = Name::new_root(crate::resolve::ident(head));
        let owner = self.owner?;
        let (scope, hygiene) = self.context(at, &name)?;
        let resolver = resolver_for_scope(db, owner, scope);
        use crate::flow::Reference;
        use hir_def::{HasModule, resolver::HasResolver};
        let path = name_path(name.clone());
        let (decl, import): (ModuleDefId, _) = match ns {
            Namespace::Value => {
                let ResolveValueResult::ValueNs(v) =
                    resolver.resolve_path_in_value_ns(db, &path, hygiene)?
                else {
                    return None;
                };
                let def: ModuleDefId = match v {
                    ValueNs::FunctionId(d) => d.into(),
                    ValueNs::ConstId(d) => d.into(),
                    ValueNs::StaticId(d) => d.into(),
                    ValueNs::StructId(d) => d.into(),
                    ValueNs::EnumVariantId(d) => d.into(),
                    _ => return None,
                };
                let scopes = ExprScopes::of(db, owner);
                let import = scopes.scope_chain(scope).find_map(|s| {
                    let block = scopes.block(s)?;
                    let map = block_def_map(db, block);
                    let i = map[map.root_module_id()].scope.get(&name).values?;
                    (i.def == def).then_some(i.import).flatten()
                });
                (def, import)
            }
            Namespace::Type => {
                let (v, None, i) = resolver.resolve_path_in_type_ns(db, &path)? else {
                    return None;
                };
                let d = match v {
                    TypeNs::AdtId(d) | TypeNs::AdtSelfType(d) => d.into(),
                    TypeNs::EnumVariantId(d) => d.into(),
                    TypeNs::TypeAliasId(d) => d.into(),
                    TypeNs::TraitId(d) => d.into(),
                    TypeNs::ModuleId(d) => d.into(),
                    _ => return None,
                };
                (d, i.and_then(|i| i.import_or_glob()))
            }
            Namespace::Macro => {
                let m = resolver.resolve_path_as_macro(db, path.mod_path()?, None)?;
                (m.def.into(), m.import.and_then(|i| i.import_or_glob()))
            }
        };
        let r = owner.resolver(db);
        let at_destination = match ns {
            Namespace::Macro => r
                .resolve_path_as_macro(db, path.mod_path()?, None)
                .is_some_and(|v| ModuleDefId::from(v.def) == decl),
            Namespace::Type => {
                r.resolve_module_path_in_items(db, path.mod_path()?)
                    .take_types()
                    == Some(decl)
            }
            Namespace::Value => {
                r.resolve_module_path_in_items(db, path.mod_path()?)
                    .take_values()
                    == Some(decl)
            }
        };
        if let Some(i) = import
            && let Some(reference) = self.import_reference(i)
        {
            return Some((reference, at_destination));
        }
        if at_destination {
            return None;
        }
        let id = decl.module(db)?;
        if id.block(db).is_none() || id.krate(db) != owner.module(db).krate(db) {
            return None;
        }
        let range = definition_source(&hir::Semantics::new(db), decl.into())?;
        let pos = range
            .file_id
            .original_call_node(db)
            .map(|s| s.value.text_range())
            .unwrap_or_else(|| range.value.text_range());
        (range.file_id.original_file_respecting_includes(db)
            == self.file.original_file_respecting_includes(db))
        .then(|| {
            (
                Reference {
                    import: None,
                    expansion: self.positions.source(pos),
                },
                false,
            )
        })
    }
}

impl crate::condition::Case {
    pub fn options(&self, owner: &str) -> cfg::CfgOptions {
        let mut options: cfg::CfgOptions = self
            .facts
            .iter()
            .chain(self.fixed.borrow().iter())
            .filter(|((unit, _), v)| (unit == owner || unit == self.platform(owner)) && **v)
            .filter_map(|((_, text), _)| {
                let p = ra_ap_syntax::ast::make::cfg_flag(text);
                match cfg::CfgExpr::parse_from_ast(p) {
                    cfg::CfgExpr::Atom(a) => Some(a),
                    _ => None,
                }
            })
            .collect();
        for flag in ["unix", "windows"] {
            if self.facts.get(&(
                self.platform(owner).into(),
                format!("target_family=\"{flag}\""),
            )) == Some(&true)
                && let cfg::CfgExpr::Atom(a) =
                    cfg::CfgExpr::parse_from_ast(ast::make::cfg_flag(flag))
            {
                options.extend([a])
            }
        }
        options
    }
}

impl Scope {
    fn observe(&self, range: TextRange, name: &str, method: bool) {
        let Some(owner) = self.owner else {
            return;
        };
        let Some(case) = &self.case else { return };
        let db: &Db = &self.db;
        let root = self.file.parse_or_expand(db);
        let Some(site) = root
            .text_range()
            .contains_range(range)
            .then(|| root.covering_element(range))
        else {
            return;
        };
        let blocks: Vec<_> = site.ancestors().filter_map(ast::StmtList::cast).collect();
        let (_, map) = Body::with_source_map(db, owner);
        for block in &blocks {
            for call in block
                .syntax()
                .children()
                .filter_map(crate::symbol::statement_macro)
            {
                if map.expansion(InFile::new(self.file, &call)).is_none() {
                    call.syntax()
                        .ancestors()
                        .take_while(|n| n != block.syntax())
                        .all(|n| case.active("", &n));
                }
            }
        }
        for (_, id) in map.expansions() {
            let file = hir_expand::HirFileId::from(*id);
            let Some(origin) = file.original_call_node(db) else {
                continue;
            };
            if Some(origin.file_id) != self.file.file_id() {
                continue;
            }
            let origin = &origin.value;
            if !blocks.iter().any(|b| {
                b.syntax()
                    .children()
                    .filter_map(crate::symbol::statement_macro)
                    .any(|m| m.syntax() == origin)
            }) {
                continue;
            }
            for n in file.parse_or_expand(db).children() {
                let relevant = if let Some(u) = ast::Use::cast(n.clone()) {
                    u.syntax()
                        .descendants()
                        .filter_map(ast::UseTree::cast)
                        .filter(|t| t.use_tree_list().is_none())
                        .any(|t| {
                            method
                                || t.star_token().is_some()
                                || t.rename().map_or_else(
                                    || {
                                        crate::resolve::import_path(&t).rsplit("::").next()
                                            == Some(name)
                                    },
                                    |r| r.name().is_some_and(|n| n.text() == name),
                                )
                        })
                } else if let Some(l) = ast::LetStmt::cast(n.clone()) {
                    !method
                        && origin.text_range().end() <= range.start()
                        && l.pat().is_some_and(|p| {
                            crate::resolve::pattern_names(&p).iter().any(|n| n == name)
                        })
                } else {
                    !method
                        && n.children()
                            .find_map(ast::Name::cast)
                            .is_some_and(|n| n.text() == name)
                };
                if relevant {
                    case.active("", &n);
                }
            }
        }
    }
}

fn name_path(name: Name) -> Path {
    Path::from_known_path_with_no_generic(ModPath::from_segments(PathKind::Plain, [name]))
}

fn module_path(db: &Db, module: hir_def::ModuleId) -> String {
    let mut names = std::iter::successors(Some(module), |m| m.containing_module(db))
        .filter_map(|m| m.name(db))
        .map(|n| n.as_str().to_owned())
        .collect::<Vec<_>>();
    names.reverse();
    names.join("::")
}
