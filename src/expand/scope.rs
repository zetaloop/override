use std::fmt;

use crate::{Result as EditResult, Source, flow::Reference, source::Location, symbol::Namespace};
use base_db::{
    CrateGraphBuilder, CrateOrigin, CrateWorkspaceData, CratesMap, FileChange, FileId, FileSet,
    FileSourceRootInput, FileText, Files, Nonce, SourceDatabase, SourceRoot, SourceRootId,
    SourceRootInput, TargetKind, VfsPath,
};
use hir_def::{
    AdtId, AssocItemId, DefWithBodyId, Lookup, ModuleDefId,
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
use ra_ap_syntax::{AstNode, TextRange, TextSize, ast, ast::HasName};
use salsa::Durability;
use triomphe::Arc;

#[salsa::db]
#[derive(Clone, Default)]
struct Db {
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
    case: Option<std::rc::Rc<crate::condition::Case>>,
    db: Db,
    owner: DefWithBodyId,
    file: hir_expand::HirFileId,
    expressions: Vec<(TextRange, ExprId)>,
}

impl Scope {
    pub fn new(source: &Source, owner: &Location) -> Option<Self> {
        let mut db = Db::default();
        base_db::set_all_crates_with_durability(&mut db, [], Durability::HIGH);
        base_db::LibraryRoots::new(&db, Default::default());
        base_db::LocalRoots::new(&db, Default::default());
        hir_def::set_expand_proc_attr_macros(&mut db, false);
        let mut files = FileSet::default();
        let mut change = FileChange::default();
        let mut root = None;
        for (i, file) in source.roots().enumerate() {
            let id = FileId::from_raw(i as u32);
            let path = if file.module.is_empty() {
                root = Some(id);
                "/lib.rs".into()
            } else {
                format!("/{}.rs", file.module.replace("::", "/"))
            };
            files.insert(id, VfsPath::new_virtual_path(path));
            change.change_file(id, Some(file.root.to_string()));
        }
        change.set_roots(vec![SourceRoot::new_local(files)]);
        let mut graph = CrateGraphBuilder::default();
        let krate = graph.add_crate_root(
            root.unwrap_or(FileId::from_raw(0)),
            source.edition(),
            None,
            None,
            source
                .world
                .as_ref()
                .map_or_else(Default::default, |c| c.options("")),
            None,
            Default::default(),
            CrateOrigin::Local {
                repo: None,
                name: None,
            },
            vec![],
            TargetKind::Lib {
                is_proc_macro: false,
            },
            Arc::new(base_db::AbsPathBuf::assert_utf8(
                std::env::current_dir().ok()?,
            )),
            Arc::new(CrateWorkspaceData {
                target: Err("source has no compilation target".into()),
                toolchain: None,
            }),
        );
        change.set_crate_graph(graph);
        let krate = change.apply(&mut db)?[&krate];
        let mut modules = crate_def_map(&db, krate)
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
                associated(&i.impl_items(&db).items)
            }
            for t in m.scope.declarations() {
                if let ModuleDefId::TraitId(t) = t {
                    associated(&t.trait_items(&db).items)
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
                let loc = f.lookup(&db).source(&db);
                if loc
                    .file_id
                    .file_id()
                    .is_some_and(|id| id.file_id(&db) == FileId::from_raw(0))
                {
                    let range = loc.value.syntax().text_range();
                    if range != owner.range() {
                        if range.contains_range(owner.range()) {
                            modules.extend(
                                Body::of(&db, f.into())
                                    .blocks(&db)
                                    .flat_map(|(_, map)| map.modules().map(|(_, m)| m)),
                            );
                        }
                        continue;
                    }
                    let owner = f.into();
                    let (body, map) = Body::with_source_map(&db, owner);
                    let expressions = body
                        .exprs()
                        .filter_map(|(id, _)| {
                            let src = map.expr_syntax(id).ok()?;
                            let node = src.value.to_node(&src.file_id.parse_or_expand(&db));
                            let r = InFile::new(src.file_id, node.syntax())
                                .original_file_range_with_macro_call_input(&db);
                            Some((r.range, id))
                        })
                        .collect();
                    return Some(Self {
                        case: source.world.clone(),
                        db: db.clone(),
                        owner,
                        file: loc.file_id,
                        expressions,
                    });
                }
            }
        }
        None
    }

    pub fn macro_declaration(&self, range: TextRange) -> Option<TextRange> {
        let db = &self.db;
        let syntax = self.file.parse_or_expand(db);
        if !syntax.text_range().contains_range(range) {
            return None;
        }
        let call = syntax
            .covering_element(range)
            .ancestors()
            .find_map(ast::MacroCall::cast)?;
        let (_, map) = Body::with_source_map(db, self.owner);
        let id = map.expansion(InFile::new(self.file, &call))?;
        let def = id.loc(db).def.ast_id();
        let file = def.either(|a| a.file_id, |a| a.file_id);
        let original = file.original_call_node(db)?;
        (original.file_id.file_id(db) == FileId::from_raw(0)).then(|| original.value.text_range())
    }

    pub fn imports(&self, range: TextRange, name: &str) -> Vec<(TextRange, ast::UseTree)> {
        self.observe(range, name, true);
        let db = &self.db;
        let Some((scope, _)) = self.context(range, &Name::new_root(name)) else {
            return Vec::new();
        };
        let scopes = ExprScopes::of(db, self.owner);
        let krate = resolver_for_scope(db, self.owner, scope).krate();
        let mut found = Vec::new();
        for block in scopes.scope_chain(scope).filter_map(|s| scopes.block(s)) {
            let map = block_def_map(db, block);
            for id in map[map.root_module_id()].scope.all_macro_calls() {
                let file = hir_expand::HirFileId::from(id);
                if let Some(origin) = file.original_call_node(db)
                    && origin.file_id.file_id(db) == FileId::from_raw(0)
                {
                    found.extend(
                        file.parse_or_expand(db)
                            .children()
                            .filter_map(ast::Use::cast)
                            .filter(|u| {
                                hir_expand::attrs::collect_item_tree_attrs(
                                    u,
                                    || krate.cfg_options(db),
                                    |_, _| std::ops::ControlFlow::<()>::Continue(()),
                                )
                                .is_none()
                            })
                            .flat_map(|u| u.syntax().descendants().filter_map(ast::UseTree::cast))
                            .filter(|t| t.use_tree_list().is_none())
                            .map(|t| (origin.value.text_range(), t)),
                    );
                }
            }
        }
        found
    }

    fn context(&self, at: TextRange, name: &Name) -> Option<(Option<ScopeId>, HygieneId)> {
        let db = &self.db;
        let body = Body::of(db, self.owner);
        let scopes = ExprScopes::of(db, self.owner);
        let (id,_,exact)=self.expressions.iter().filter_map(|&(r,id)|{
            if !r.contains_range(at){return None}
            let exact=matches!(&body[id],Expr::Path(p) if p.mod_path().is_some_and(|p|p.segments()==std::slice::from_ref(name)));
            Some((id,r.len(),exact))
        }).min_by_key(|(_,len,exact)|(!exact,*len))?;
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
        let scope = Self::new(source, caller).ok_or_else(|| {
            format!("cannot resolve `{name}` in the enclosing function after macro expansion")
        })?;
        scope.observe(at, name, false);
        let db = &scope.db;
        let (_, map) = Body::with_source_map(db, scope.owner);
        let file = base_db::EditionedFileId::new(db, FileId::from_raw(0), source.edition());
        let mut macros = super::Macros::default();
        for site in calls {
            let mut pending = vec![InFile::new(
                file.into(),
                ast::MacroCall::cast(site.node.clone()).unwrap(),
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
                    return Err(format!("cannot resolve declarations from `{}` at {:?} for block-local function `{name}`",call.value,site.range()).into());
                }
            }
        }
        let symbol = Name::new_root(name.trim_start_matches("r#"));
        let (s, hygiene) = scope
            .context(at, &symbol)
            .ok_or("block-local call has no scope")?;
        let resolver = resolver_for_scope(db, scope.owner, s);
        let Some(ResolveValueResult::ValueNs(resolved)) =
            resolver.resolve_path_in_value_ns(db, &name_path(symbol), hygiene)
        else {
            return Err(format!(
                "cannot resolve block-local call to `{name}` after macro expansion"
            )
            .into());
        };
        if let ValueNs::LocalBinding(b) = resolved {
            let pat = map
                .patterns_for_binding(b)
                .iter()
                .find_map(|&p| map.pat_syntax(p).ok())
                .ok_or("macro binding has no source position")?;
            let tree = pat.value.to_node(&pat.file_id.parse_or_expand(db));
            return Ok(Some((
                "binding",
                InFile::new(pat.file_id, tree.syntax())
                    .original_file_range_with_macro_call_input(db)
                    .range,
            )));
        }
        if let ValueNs::FunctionId(f) = resolved {
            let src = f.lookup(db).source(db);
            if src
                .file_id
                .file_id()
                .is_some_and(|id| id.file_id(db) == FileId::from_raw(0))
                && src.value.syntax().text_range() == helper
            {
                return Ok(None);
            }
        }
        if let Some(Reference {
            import: Some(tree),
            expansion,
        }) = scope.reference(at, name, Namespace::Value)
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
        Ok(Some(("declaration", range)))
    }

    pub fn reference(&self, at: TextRange, name: &str, namespace: Namespace) -> Option<Reference> {
        self.observe(at, name, false);
        let db = &self.db;
        let name = Name::new_root(name.trim_start_matches("r#"));
        let (scope, hygiene) = self.context(at, &name)?;
        let resolver = resolver_for_scope(db, self.owner, scope);
        let path = name_path(name.clone());
        let (file, import) = match namespace {
            Namespace::Value => {
                let ResolveValueResult::ValueNs(value) =
                    resolver.resolve_path_in_value_ns(db, &path, hygiene)?
                else {
                    return None;
                };
                let (def, file): (ModuleDefId, _) = match value {
                    ValueNs::LocalBinding(_) => {
                        return Some(Reference {
                            import: None,
                            expansion: None,
                        });
                    }
                    ValueNs::FunctionId(f) => (f.into(), f.lookup(db).id.file_id),
                    ValueNs::ConstId(c) => (c.into(), c.lookup(db).id.file_id),
                    ValueNs::StaticId(s) => (s.into(), s.lookup(db).id.file_id),
                    ValueNs::StructId(s) => (s.into(), s.lookup(db).id.file_id),
                    ValueNs::EnumVariantId(v) => (v.into(), v.lookup(db).id.file_id),
                    _ => return None,
                };
                let scopes = ExprScopes::of(db, self.owner);
                let import = scopes.scope_chain(scope).find_map(|s| {
                    let block = scopes.block(s)?;
                    let blocks = block_def_map(db, block);
                    let item = blocks[blocks.root_module_id()].scope.get(&name).values?;
                    (item.def == def).then_some(item.import).flatten()
                });
                (file, import)
            }
            Namespace::Type => {
                let (ty, None, import) = resolver.resolve_path_in_type_ns(db, &path)? else {
                    return None;
                };
                let file = match ty {
                    TypeNs::AdtId(AdtId::StructId(id)) => id.lookup(db).id.file_id,
                    TypeNs::AdtId(AdtId::EnumId(id)) => id.lookup(db).id.file_id,
                    TypeNs::AdtId(AdtId::UnionId(id)) => id.lookup(db).id.file_id,
                    TypeNs::TypeAliasId(id) => id.lookup(db).id.file_id,
                    TypeNs::TraitId(id) => id.lookup(db).id.file_id,
                    TypeNs::ModuleId(id) => id.def_map(db)[id].definition_source_file_id(),
                    _ => return None,
                };
                (file, import.and_then(|i| i.import_or_glob()))
            }
            Namespace::Macro => {
                let m = resolver.resolve_path_as_macro(db, path.mod_path()?, None)?;
                (
                    m.def
                        .definition(db)
                        .ast_id()
                        .either(|a| a.file_id, |a| a.file_id),
                    m.import.and_then(|i| i.import_or_glob()),
                )
            }
        };
        let original = |file: hir_expand::HirFileId| {
            file.original_call_node(db)
                .filter(|n| n.file_id.file_id(db) == FileId::from_raw(0))
                .map(|n| n.value.text_range())
        };
        if let Some(import) = import {
            let (u, i) = match import {
                ImportOrGlob::Import(i) => (i.use_, i.idx),
                ImportOrGlob::Glob(i) => (i.use_, i.idx),
            };
            let src = u.child_source(db);
            if src.file_id.original_file(db).file_id(db) != FileId::from_raw(0) {
                return None;
            }
            return Some(Reference {
                import: Some(src.value[i].clone()),
                expansion: original(src.file_id),
            });
        }
        Some(Reference {
            import: None,
            expansion: Some(original(file)?),
        })
    }
}

impl crate::condition::Case {
    pub fn options(&self, owner: &str) -> cfg::CfgOptions {
        self.facts
            .iter()
            .filter(|((unit, _), v)| unit == owner && **v)
            .filter_map(|((_, text), _)| {
                let p = ra_ap_syntax::ast::make::cfg_flag(text);
                match cfg::CfgExpr::parse_from_ast(p) {
                    cfg::CfgExpr::Atom(a) => Some(a),
                    _ => None,
                }
            })
            .collect()
    }
}

impl Scope {
    fn observe(&self, range: TextRange, name: &str, method: bool) {
        let Some(case) = &self.case else { return };
        let db = &self.db;
        let root = self.file.parse_or_expand(db);
        let Some(site) = root
            .text_range()
            .contains_range(range)
            .then(|| root.covering_element(range))
        else {
            return;
        };
        let blocks: Vec<_> = site.ancestors().filter_map(ast::StmtList::cast).collect();
        let (_, map) = Body::with_source_map(db, self.owner);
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
