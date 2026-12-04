mod fields;
mod imports;

use super::*;
use crate::condition::Case;
use ra_ap_syntax::SyntaxNode;

#[derive(Clone, Debug)]
pub(crate) struct File {
    pub path: VfsPath,
    pub module: String,
    pub conditions: Vec<crate::condition::Predicate>,
    pub text: Option<std::rc::Rc<str>>,
    pub syntax: SyntaxNode,
    pub positions: super::inputs::Positions,
}

type RootKey = (String, VfsPath, base_db::TargetKind, ra_ap_syntax::Edition);

#[derive(Default)]
struct Root {
    key: Option<RootKey>,
    members: Vec<FileId>,
    library: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Session {
    model: Model,
    #[cfg(feature = "build")]
    parsed: std::rc::Rc<std::cell::RefCell<Parsed>>,
}

#[cfg(feature = "build")]
type Parsed = std::collections::HashMap<
    (std::path::PathBuf, ra_ap_syntax::Edition),
    (std::rc::Rc<str>, SyntaxNode),
>;

#[derive(Clone, Default)]
pub(crate) struct Model(Arc<std::sync::Mutex<SessionState>>);

impl std::fmt::Debug for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Model")
    }
}

#[derive(Default)]
struct SessionState {
    db: Option<Db>,
    busy: bool,
    ws: Option<Arc<CrateWorkspaceData>>,
    next_file: u32,
    unused: Vec<FileId>,
    files: std::collections::HashMap<(SourceRootId, VfsPath), (FileId, Arc<str>)>,
    roots: Vec<Root>,
}

impl SessionState {
    fn root(&mut self, key: RootKey, library: bool) -> usize {
        if let Some(i) = self.roots.iter().position(|r| r.key.as_ref() == Some(&key)) {
            return i;
        }
        let root = Root {
            key: Some(key),
            members: Vec::new(),
            library,
        };
        if let Some((i, vacant)) = self
            .roots
            .iter_mut()
            .enumerate()
            .find(|(_, r)| r.key.is_none())
        {
            *vacant = root;
            i
        } else {
            self.roots.push(root);
            self.roots.len() - 1
        }
    }

    fn retire_files(&mut self, db: &mut Db, present: impl Fn(FileId) -> bool) -> bool {
        self.files.retain(|(root, _), (id, _)| {
            if self.roots[root.0 as usize].library || present(*id) {
                return true;
            }
            db.set_file_text_with_durability(*id, "", Durability::LOW);
            self.unused.push(*id);
            false
        });
        let mut changed = false;
        for (i, root) in self.roots.iter_mut().enumerate() {
            if root.key.is_some() && !root.library && !root.members.iter().copied().any(&present) {
                *root = Root::default();
                let empty = SourceRoot::new_local(FileSet::default());
                db.set_source_root_with_durability(
                    SourceRootId(i as u32),
                    Arc::new(empty),
                    Durability::LOW,
                );
                changed = true;
            }
        }
        changed
    }
}

pub(super) struct Lease {
    session: Option<Model>,
    db: Option<Db>,
}

impl Lease {
    pub fn is_shared(&self) -> bool {
        self.session.is_some()
    }
}

impl std::ops::Deref for Lease {
    type Target = Db;
    fn deref(&self) -> &Db {
        self.db.as_ref().expect("active Salsa database")
    }
}

impl std::ops::DerefMut for Lease {
    fn deref_mut(&mut self) -> &mut Db {
        self.db.as_mut().expect("active Salsa database")
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(session) = &self.session
            && let Some(db) = self.db.take()
        {
            session.release(db);
        }
    }
}

impl Model {
    fn acquire(&self) -> Option<Self> {
        let mut state = self.0.lock().unwrap();
        if state.busy {
            return None;
        }
        state.busy = true;
        Some(self.clone())
    }

    fn init_db() -> Db {
        let mut db = Db::default();
        base_db::set_all_crates_with_durability(&mut db, [], Durability::HIGH);
        base_db::LibraryRoots::new(&db, Default::default());
        base_db::LocalRoots::new(&db, Default::default());
        hir_expand::proc_macro::ProcMacros::init_default(&db, Durability::HIGH);
        hir_def::set_expand_proc_attr_macros(&mut db, false);
        db
    }

    fn release(&self, db: Db) {
        let mut state = self.0.lock().unwrap();
        state.db = Some(db);
        state.busy = false;
    }
}

#[cfg(feature = "build")]
impl From<Model> for Session {
    fn from(model: Model) -> Self {
        Self {
            model,
            ..Default::default()
        }
    }
}

#[cfg(feature = "build")]
impl Session {
    pub fn parse(
        &self,
        path: &std::path::Path,
        edition: ra_ap_syntax::Edition,
        raw: String,
    ) -> (std::rc::Rc<str>, SyntaxNode) {
        let mut parsed = self.parsed.borrow_mut();
        let key = (path.to_path_buf(), edition);
        if let Some((old_text, node)) = parsed.get(&key)
            && old_text.as_ref() == raw.as_str()
        {
            return (old_text.clone(), node.clone());
        }
        let node = ra_ap_syntax::SourceFile::parse(&raw, edition).syntax_node();
        let rc: std::rc::Rc<str> = raw.into();
        parsed.insert(key, (rc.clone(), node.clone()));
        (rc, node)
    }
}

#[derive(Clone)]
pub(crate) struct Unit {
    pub files: Vec<File>,
    pub root: VfsPath,
    pub edition: ra_ap_syntax::Edition,
    pub world: String,
    pub available: Vec<String>,
    pub fixed: Vec<String>,
    pub current: Option<VfsPath>,
    pub kind: base_db::TargetKind,
    pub deps: Vec<(String, usize)>,
}

pub(crate) struct CallGraph {
    library: crate::condition::Sysroot,
    inventory: Vec<Inventory>,
    world: std::rc::Rc<Case>,
    pub(in super::super) scope: Scope,
    crates: Vec<base_db::Crate>,
    caller: base_db::EditionedFileId,
    files: std::collections::HashMap<FileId, (String, SyntaxNode)>,
}

impl CallGraph {
    pub(crate) fn test_attribute(&self, owner: &str, node: &SyntaxNode, path: &ast::Path) -> bool {
        use hir_def::resolver::HasResolver;
        let Some(index) = self.inventory.iter().position(|u| u.owner == owner) else {
            return false;
        };
        let inv = &self.inventory[index];
        let name = crate::resolve::path_name(path);
        let root = node.ancestors().last().unwrap();
        let mut at =
            Location::root(root.clone(), self.caller.edition(&*self.scope.db)).at(node.clone());
        at.krate = owner.into();
        if let Some((m, _, _)) = inv.roots.iter().find(|(_, r, _)| r == &root) {
            at.module.clone_from(m);
        }
        self.observe(index, &name, &at, Some(Namespace::Macro));
        let db: &Db = &self.scope.db;
        let Some(path) = ModPath::from_src(db, path.clone(), &mut |_| {
            span::SyntaxContext::root(at.edition)
        }) else {
            return false;
        };
        if path
            .as_ident()
            .and_then(hir_expand::builtin::find_builtin_attr)
            .is_some_and(|e| e.is_test())
        {
            self.world.request_types();
        }
        let sema = hir::Semantics::new(db);
        let krate = self.crates[index];
        let module = || {
            if index == 0 && root == self.scope.original {
                let tree = sema.parse_or_expand(self.scope.file);
                let n = tree
                    .covering_element(self.scope.positions.model(node.text_range()))
                    .ancestors()
                    .next()?;
                if let Some(scope) = sema.scope(&n) {
                    return Some(hir_def::ModuleId::from(scope.module()));
                }
            }
            crate_def_map(db, krate)
                .modules()
                .map(|(id, _)| id)
                .find(|&m| super::module_path(db, m) == crate::resolve::module_path(&at))
        };
        let Some(module) = module() else {
            return false;
        };
        let def = module.resolver(db).resolve_path_as_macro_def(
            db,
            &path,
            Some(hir_def::nameres::MacroSubNs::Attr),
        );
        if !def.is_some_and(
            |d| matches!(d.kind,hir_expand::MacroDefKind::BuiltInAttr(_,e) if e.is_test()),
        ) {
            return false;
        }
        let Some(ident) = path.as_ident() else {
            return true;
        };
        let map = module.def_map(db);
        if map[module].scope.get(ident).take_macros().is_some() {
            return true;
        }
        // A missing import can shadow an otherwise visible prelude attribute.
        !map.diagnostics().iter().any(|d| {
            let hir_def::nameres::diagnostics::DefDiagnosticKind::UnresolvedImport { id, index } =
                &d.kind
            else {
                return false;
            };
            if d.in_module != module {
                return false;
            }
            let u = hir_def::src::use_tree_to_ast(db, *id, *index);
            u.star_token().is_some()
                || u.rename()
                    .map_or_else(
                        || u.path()?.segment()?.name_ref().map(|n| n.to_string()),
                        |r| r.name().map(|n| n.to_string()),
                    )
                    .is_some_and(|n| crate::resolve::ident(&n) == ident.as_str())
        })
    }

    pub(in super::super) fn is_shared(&self) -> bool {
        self.scope.db.is_shared()
    }

    pub(crate) fn scope(&self) -> &Scope {
        &self.scope
    }

    pub(crate) fn observe_paths(&self, at: &Location, node: &SyntaxNode) {
        let Some(unit) = self.inventory.iter().position(|u| u.owner == at.krate) else {
            return;
        };
        for path in node.descendants().filter_map(ast::Path::cast) {
            if path.parent_path().is_none()
                && let Some(ns) = crate::symbol::path_namespace(&path)
            {
                self.observe(
                    unit,
                    &crate::resolve::path_name(&path),
                    &at.at(path.syntax().clone()),
                    Some(ns),
                );
            }
        }
    }

    pub(crate) fn callable(&self, at: &Location) -> Option<Location> {
        let db: &Db = &self.scope.db;
        let caller = self.scope.file;
        self.observe_paths(at, &at.node);
        self.observe_method(at);
        if !at.parents.is_empty() && !self.world.request_types() {
            return None;
        }
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(caller);
            let range = self.scope.positions.model(at.range());
            let def =
                if let Some(call) = super::in_source::<ast::MethodCallExpr>(&sema, &tree, range) {
                    hir::ModuleDef::from(sema.resolve_method_call(&call)?)
                } else if let Some(call) = super::in_source::<ast::CallExpr>(&sema, &tree, range) {
                    let expr = call.expr()?;
                    if let ast::Expr::PathExpr(p) = &expr
                        && let Some(hir::PathResolution::Def(d @ hir::ModuleDef::Function(_))) =
                            sema.resolve_path(&p.path()?)
                    {
                        d
                    } else {
                        match sema.resolve_expr_as_callable(&expr)?.kind() {
                            hir::CallableKind::Function(f) => f.into(),
                            hir::CallableKind::TupleStruct(s) => s.into(),
                            hir::CallableKind::TupleEnumVariant(v) => v.into(),
                            _ => return None,
                        }
                    }
                } else {
                    let pat = super::in_source::<ast::TupleStructPat>(&sema, &tree, range)?;
                    let hir::PathResolution::Def(def) = sema.resolve_path(&pat.path()?)? else {
                        return None;
                    };
                    def
                };
            self.definition(&sema, def, at)
        })
    }

    pub(crate) fn observe_method(&self, at: &Location) {
        let Some(i) = self.inventory.iter().position(|u| u.owner == at.krate) else {
            return;
        };
        for n in at.ancestors() {
            if let Some(list) = ast::StmtList::cast(n.clone()) {
                for u in list.syntax().children().filter_map(ast::Use::cast) {
                    for t in u
                        .syntax()
                        .descendants()
                        .filter_map(ast::UseTree::cast)
                        .filter(|t| t.use_tree_list().is_none())
                    {
                        self.observe(
                            i,
                            &crate::resolve::import_path(&t),
                            &at.at(t.syntax().clone()),
                            Some(Namespace::Type),
                        );
                    }
                }
            }
            if let Some(f) = ast::Fn::cast(n) {
                if let Some(p) = f.param_list() {
                    self.observe_paths(at, p.syntax());
                }
                for n in f.syntax().children().filter(|n| {
                    ast::WhereClause::can_cast(n.kind())
                        || ast::GenericParamList::can_cast(n.kind())
                }) {
                    self.observe_paths(at, &n);
                }
                break;
            }
        }
    }

    pub(crate) fn qualifier(&self, at: &Location) -> Option<String> {
        use hir::{HirDisplay, db::HirDatabase};
        use hir_def::{ItemContainerId, hir::generics::GenericParams};
        use hir_ty::{InferenceResult, next_solver::DbInterner};
        let db: &Db = &self.scope.db;
        self.observe_method(at);
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(self.scope.file);
            let call = super::in_source::<ast::MethodCallExpr>(
                &sema,
                &tree,
                self.scope.positions.model(at.range()),
            )?;
            let owner = self.scope.owner?;
            let (_, map) = Body::with_source_map(db, owner);
            let expr = map
                .node_expr(InFile::new(
                    sema.hir_file_for(call.syntax()),
                    &ast::Expr::MethodCallExpr(call.clone()),
                ))?
                .as_expr()?;
            let (f, args) = InferenceResult::of(db, owner).method_resolution(expr)?;
            let scope = sema.scope(call.syntax())?;
            let module = scope.module();
            let write = |ty: hir_ty::next_solver::Ty<'_>| {
                use ast::HasGenericArgs;
                let text = ty.display_source_code(db, module.into(), false).ok()?;
                let Some((adt, _)) = ty.as_adt() else {
                    return Some(text);
                };
                let def = hir::ModuleDef::Adt(adt.into());
                let ast::Type::PathType(path) = crate::fragment::ty(&text, at.edition).ok()? else {
                    return None;
                };
                let path = path.path()?;
                if scope.speculative_resolve(&path) == Some(hir::PathResolution::Def(def)) {
                    return Some(text);
                }
                let full = module.find_use_path(
                    db,
                    def,
                    hir::PrefixKind::ByCrate,
                    super::render::config(db, module.into()),
                )?;
                let args = path
                    .segment()?
                    .generic_arg_list()
                    .map(|l| l.to_string())
                    .unwrap_or_default();
                Some(format!("{}{args}", full.display(db, at.edition)))
            };
            match f.lookup(db).container {
                ItemContainerId::ImplId(i) => {
                    let ty = db
                        .impl_self_ty(i)
                        .instantiate(DbInterner::new_with(db, module.krate(db).base()), args)
                        .skip_norm_wip();
                    Some(format!("<{}>", write(ty)?))
                }
                ItemContainerId::TraitId(t) => {
                    let path = module.find_use_path(
                        db,
                        hir::ModuleDef::Trait(t.into()),
                        hir::PrefixKind::ByCrate,
                        super::render::config(db, module.into()),
                    )?;
                    let path = path.display(db, at.edition);
                    let mut values =
                        args.iter()
                            .take(GenericParams::of(db, t.into()).len())
                            .map(|a| {
                                if let Some(t) = a.ty() {
                                    write(t)
                                } else {
                                    a.display_source_code(db, module.into(), false).ok()
                                }
                            });
                    let owner = values.next()??;
                    let receiver = sema
                        .type_of_expr(&call.receiver()?)?
                        .original
                        .strip_references();
                    let trait_ = hir::Trait::from(t);
                    for i in hir::Impl::all_for_type(db, receiver.clone()) {
                        if i.trait_(db) == Some(trait_)
                            && let Some(src) = sema.source(i)
                            && let Some(unit) = self
                                .crates
                                .iter()
                                .position(|&k| k == i.module(db).krate(db).base())
                        {
                            for n in src.value.syntax().ancestors() {
                                self.world.active(&self.inventory[unit].owner, &n);
                            }
                        }
                    }
                    let member = Name::new_root(crate::resolve::ident(call.name_ref()?.text()));
                    let mut items = Vec::new();
                    receiver.iterate_path_candidates(
                        db,
                        &scope,
                        &scope.visible_traits().0,
                        Some(&member),
                        |i| {
                            if !items.contains(&i) {
                                items.push(i);
                            }
                            None::<()>
                        },
                    );
                    if matches!(items.as_slice(),[i] if i.as_function().is_some_and(|m|m==hir::Function::from(f)))
                    {
                        return Some(format!("<{owner}>"));
                    }
                    let args = values.collect::<Option<Vec<_>>>()?;
                    Some(if args.is_empty() {
                        format!("<{owner} as {path}>")
                    } else {
                        format!("<{owner} as {path}<{}>>", args.join(", "))
                    })
                }
                _ => None,
            }
        })
    }

    pub(crate) fn definition(
        &self,
        sema: &hir::Semantics<'_, Db>,
        def: hir::ModuleDef,
        at: &Location,
    ) -> Option<Location> {
        let src = super::definition_source(sema, def)?;
        self.source_location(src, def.module(sema.db)?.krate(sema.db), at)
    }

    fn source_location(
        &self,
        src: InFile<SyntaxNode>,
        krate: hir::Crate,
        at: &Location,
    ) -> Option<Location> {
        let db: &Db = &self.scope.db;
        let id = src.file_id.original_file(db);
        let krate = base_db::Crate::from(krate);
        let i = self.crates.iter().position(|&c| c == krate)?;
        let original = src.file_id.file_id().and_then(|_| {
            if id == self.caller
                && let Some(r) = self.scope.positions.source(src.value.text_range())
            {
                Some((at.file_root(), r))
            } else {
                let (_, root) = self.files.get(&id.file_id(db))?;
                Some((root, src.value.text_range()))
            }
        });
        let mut loc = if let Some((root, r)) = original {
            let n = root
                .covering_element(r)
                .ancestors()
                .find(|n| n.kind() == src.value.kind() && n.text_range() == r)?;
            if root == at.file_root() {
                at.at(n)
            } else {
                Location::root(root.clone(), krate.data(db).edition).at(n)
            }
        } else {
            Location::root(src.file_id.parse_or_expand(db), krate.data(db).edition).at(src.value)
        };
        loc.krate.clone_from(&self.inventory[i].owner);
        loc.module = self
            .files
            .get(&id.file_id(db))
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        loc.world = Some(self.world.clone());
        Some(loc)
    }

    fn resolved(
        &self,
        sema: &hir::Semantics<'_, Db>,
        resolution: hir::PathResolution<'_>,
        at: &Location,
    ) -> Option<Location> {
        use hir::PathResolution as R;
        let db = sema.db;
        let src = match resolution {
            R::Def(d) => return self.definition(sema, d, at),
            R::SelfType(i) => return self.definition(sema, i.self_ty(db).as_adt()?.into(), at),
            R::Local(l) => l.primary_source(db).source.map(|s| s.syntax().clone()),
            R::ConstParam(p) => sema.source(p.merge())?.map(|s| s.syntax().clone()),
            R::TypeParam(p) => sema.source(p.merge())?.map(|s| s.syntax().clone()),
            _ => return None,
        };
        self.source_location(src, self.crates[0].into(), at)
    }

    pub(crate) fn symbol(&self, at: &Location, name: &str) -> Option<Location> {
        let defs = self.symbols(at, name);
        let [d] = defs.as_slice() else { return None };
        Some(d.clone())
    }

    pub(crate) fn symbols(&self, at: &Location, name: &str) -> Vec<Location> {
        let db: &Db = &self.scope.db;
        self.observe(0, name, at, None);
        hir::attach_db(db, || {
            let path = crate::fragment::path(name, at.edition).ok()?;
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(self.scope.file);
            let range = self.scope.positions.model(at.range());
            let n = tree
                .text_range()
                .contains_range(range)
                .then(|| tree.covering_element(range))?
                .ancestors()
                .next()?;
            let scope = sema.scope(&n)?;
            let mut defs = Vec::new();
            let direct = scope.speculative_resolve(&path);
            if let Some(d) = direct.and_then(|d| self.resolved(&sema, d, at)) {
                defs.push(d);
            }
            let m = ModPath::from_src(db, path.clone(), &mut |_| {
                span::SyntaxContext::root(at.edition)
            })?;
            for i in scope.resolve_mod_path(&m) {
                if matches!(
                    (direct, i),
                    (
                        Some(hir::PathResolution::Local(_) | hir::PathResolution::ConstParam(_)),
                        hir::ItemInNs::Values(_)
                    ) | (
                        Some(hir::PathResolution::TypeParam(_)),
                        hir::ItemInNs::Types(_)
                    )
                ) {
                    continue;
                }
                if let Some(d) = self.definition(&sema, i.into_module_def(), at)
                    && !defs.iter().any(|v| v == &d)
                {
                    defs.push(d);
                }
            }
            if !defs.is_empty() {
                return Some(defs);
            }
            let parent = path.qualifier()?;
            self.observe(
                0,
                &crate::resolve::path_name(&parent),
                at,
                Some(Namespace::Type),
            );
            let hir::PathResolution::Def(owner) = scope.speculative_resolve(&parent)? else {
                return None;
            };
            let name = Name::new_root(crate::resolve::ident(path.segment()?.name_ref()?.text()));
            let items = match owner {
                hir::ModuleDef::Adt(a) => {
                    let mut found = Vec::new();
                    a.ty(db).iterate_path_candidates(
                        db,
                        &scope,
                        &scope.visible_traits().0,
                        Some(&name),
                        |it| {
                            if !found.contains(&it) {
                                found.push(it);
                            }
                            None::<()>
                        },
                    );
                    found
                }
                hir::ModuleDef::Trait(t) => t
                    .items(db)
                    .into_iter()
                    .filter(|i| i.name(db).as_ref() == Some(&name))
                    .collect(),
                _ => return None,
            };
            Some(
                items
                    .into_iter()
                    .filter_map(|i| self.definition(&sema, i.into(), at))
                    .collect(),
            )
        })
        .unwrap_or_default()
    }

    pub(crate) fn type_path(&self, context: &Location, path: &ast::Path) -> Option<String> {
        use hir_def::find_path::PrefixKind;
        let db: &Db = &self.scope.db;
        let sema = hir::Semantics::new(db);
        hir::attach_db(db, || {
            let id = if context.file_root() == &self.scope.original {
                self.caller
            } else {
                let (&f, _) = self
                    .files
                    .iter()
                    .find(|(_, (_, root))| root == context.file_root())?;
                base_db::EditionedFileId::new(db, f, context.edition)
            };
            let root = sema.parse(id).syntax().clone();
            let r = if id == self.caller {
                self.scope
                    .positions
                    .model(path.syntax().text_range() + context.offset())
            } else {
                path.syntax().text_range()
            };
            let p = super::at_range::<ast::Path>(&root, r)?;
            self.observe_paths(context, path.syntax());
            let scope = sema.scope(p.syntax())?;
            let hir::PathResolution::Def(d) = sema.resolve_path(&p)? else {
                return None;
            };
            if matches!(d, hir::ModuleDef::BuiltinType(_)) {
                return None;
            }
            if let Some(loc) = self.definition(&sema, d, context)
                && loc
                    .ancestors()
                    .iter()
                    .any(|n| ast::StmtList::can_cast(n.kind()))
            {
                return None;
            }
            let m = scope.module();
            m.find_use_path(
                db,
                d,
                PrefixKind::ByCrate,
                super::render::config(db, m.into()),
            )
            .map(|p| p.display(db, context.edition).to_string())
        })
    }

    pub(crate) fn pattern_binding(&self, at: &Location) -> Option<bool> {
        let db: &Db = &self.scope.db;
        let sema = hir::Semantics::new(db);
        let root = sema.parse_or_expand(self.scope.file);
        let pat = super::in_source::<ast::IdentPat>(
            &sema,
            &root,
            self.scope.positions.model(at.range()),
        )?;
        self.observe(0, pat.name()?.text(), at, Some(Namespace::Value));
        hir::attach_db(db, || Some(sema.resolve_bind_pat_to_const(&pat).is_none()))
    }
    pub(crate) fn declares_type(&self, at: &Location, name: &str) -> bool {
        let db: &Db = &self.scope.db;
        let sema = hir::Semantics::new(db);
        let tree = sema.parse_or_expand(self.scope.file);
        let r = self.scope.positions.model(at.range());
        self.observe(0, name, at, Some(Namespace::Type));
        let lookup = || {
            let n = tree
                .covering_element(r)
                .ancestors()
                .find(|n| n.text_range() == r && n.kind() == at.node.kind())?;
            let module = if let Some(block) = ast::StmtList::cast(n.clone()) {
                let body = Body::of(db, self.scope.owner?);
                let range = block.syntax().parent()?.text_range();
                body.blocks(db)
                    .find(|(id, _)| id.ast_id(db).to_node(db).syntax().text_range() == range)?
                    .1
                    .root_module_id()
            } else {
                let node = n
                    .parent()
                    .filter(|p| ast::Module::can_cast(p.kind()))
                    .and_then(ast::Module::cast);
                if let Some(m) = node {
                    sema.to_def(&m)?.into()
                } else {
                    sema.scope(&n)?.module().into()
                }
            };
            let id = Name::new_root(crate::resolve::ident(name));
            let item = module.def_map(db)[module].scope.get(&id).types?;
            Some(!matches!(
                item.import.and_then(|i| i.import_or_glob()),
                Some(ImportOrGlob::Glob(_))
            ))
        };
        lookup().unwrap_or(false)
    }
    pub(crate) fn path_declaration(&self, at: &Location) -> Option<Location> {
        let db: &Db = &self.scope.db;
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(self.scope.file);
            let p = super::in_source(&sema, &tree, self.scope.positions.model(at.range()))?;
            self.resolved(&sema, sema.resolve_path(&p)?, at)
        })
    }

    pub(crate) fn symbol_reference(
        &self,
        at: &Location,
        target: &Location,
    ) -> Option<(bool, Option<ast::UseTree>)> {
        use hir_def::resolver::HasResolver;
        let db: &Db = &self.scope.db;
        let name = if let Some(p) = ast::Path::cast(at.node.clone()) {
            crate::resolve::path_name(&p)
        } else {
            ast::IdentPat::cast(at.node.clone())?.name()?.to_string()
        };
        let ns = ast::Path::cast(at.node.clone()).and_then(|p| crate::symbol::path_namespace(&p));
        self.observe(0, &name, at, ns);
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(self.scope.file);
            let range = self.scope.positions.model(at.range());
            let same = |d: Location| {
                d.krate == target.krate && d.module == target.module && d.same(target)
            };
            let mod_path = |p: ast::Path| {
                ModPath::from_src(db, p, &mut |_| span::SyntaxContext::root(at.edition))
            };
            let items = |node: &SyntaxNode, path: &ModPath| {
                let module = hir_def::ModuleId::from(sema.scope(node)?.module());
                Some(module.resolver(db).resolve_module_path_in_items(db, path))
            };
            if ast::IdentPat::can_cast(at.node.kind()) {
                let p = super::in_source(&sema, &tree, range)?;
                let hit = sema
                    .resolve_bind_pat_to_const(&p)
                    .and_then(|d| self.definition(&sema, d, at))
                    .is_some_and(same);
                return Some((hit, None));
            }
            let p = super::in_source::<ast::Path>(&sema, &tree, range)?;
            let d = sema.resolve_path(&p)?;
            if !self.resolved(&sema, d, at).is_some_and(same) {
                return Some((false, None));
            }
            let route = || {
                let hir::PathResolution::Def(d) = d else {
                    return None;
                };
                let (_, import) = items(p.syntax(), &mod_path(p.clone())?)?
                    .iter_items()
                    .find(|(i, _)| hir::ItemInNs::from(*i).into_module_def() == d)?;
                let import = import?.import_or_glob()?;
                if !matches!(import, ImportOrGlob::Import(_)) {
                    return None;
                }
                let r = self.scope.import_reference(import)?;
                r.expansion.is_none().then_some(r.import)?
            };
            Some((true, route()))
        })
    }

    pub(crate) fn method_target(&self, at: &Location, desired: &ast::Path) -> Option<bool> {
        use hir::AsAssocItem;
        let db: &Db = &self.scope.db;
        hir::attach_db(db, || {
            let sema = hir::Semantics::new(db);
            let tree = sema.parse_or_expand(self.scope.file);
            let call = super::in_source::<ast::MethodCallExpr>(
                &sema,
                &tree,
                self.scope.positions.model(at.range()),
            )?;
            let receiver = sema.type_of_expr(&call.receiver()?)?.original;
            let scope = sema.scope(call.syntax())?;
            let name = desired.segment()?.name_ref()?;
            let member = Name::new_root(crate::resolve::ident(name.text()));
            let mut candidates = Vec::new();
            receiver.iterate_method_candidates(db, &scope, Some(&member), |f| {
                if !candidates.contains(&f) {
                    candidates.push(f);
                }
                None::<()>
            });
            let [f] = candidates.as_slice() else {
                return None;
            };
            let target = self.symbol(at, &crate::resolve::path_name(desired))?;
            if let Some(d) = self.definition(&sema, (*f).into(), at)
                && d.krate == target.krate
                && d.same(&target)
            {
                return Some(true);
            }
            let tr = f.as_assoc_item(db)?.container_or_implemented_trait(db)?;
            let t = tr
                .items(db)
                .into_iter()
                .find_map(|i| i.as_function().filter(|f| f.name(db) == member))?;
            let d = self.definition(&sema, t.into(), at)?;
            Some(d.krate == target.krate && d.same(&target))
        })
    }

    pub(in super::super) fn binding_names(
        &self,
        at: &Location,
        names: &mut std::collections::HashSet<String>,
    ) {
        self.observe(0, "*", at, None);
        for unit in &self.inventory {
            names.extend(
                unit.entries
                    .iter()
                    .map(|e| crate::resolve::ident(&e.name).to_owned()),
            );
        }
    }

    fn new(source: &Source, site: &Location, mut units: Vec<Unit>) -> Option<Self> {
        use salsa::Setter as _;
        let owner = site
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .map(|f| site.at(f.syntax().clone()))
            .unwrap_or_else(|| site.clone());
        let base = units.len();
        use crate::condition::Sysroot;
        let library = source
            .world
            .as_ref()
            .map_or(Sysroot::Full, |c| c.sysroot.get());
        let libraries = match library {
            Sysroot::None => &[][..],
            Sysroot::Macros => crate::sysroot::MACROS,
            Sysroot::Full => crate::sysroot::CRATES,
        };
        for (i, &(name, edition, _)) in libraries.iter().enumerate() {
            units.push(Unit {
                files: Vec::new(),
                kind: TargetKind::Lib {
                    is_proc_macro: false,
                },
                root: VfsPath::new_virtual_path(format!("/{name}/src/lib.rs")),
                edition,
                world: name.into(),
                available: Vec::new(),
                fixed: Vec::new(),
                deps: Vec::new(),
                current: None,
            });
            for u in &mut units[..base] {
                if !u.deps.iter().any(|(alias, _)| alias == name) {
                    u.deps.push((name.into(), base + i));
                }
            }
            units[base + i].deps.extend(
                crate::sysroot::CRATES[..i]
                    .iter()
                    .enumerate()
                    .map(|(j, &(n, _, _))| (n.into(), base + j)),
            );
        }
        let cwd = Arc::new(base_db::AbsPathBuf::assert_utf8(
            std::env::current_dir().ok()?,
        ));
        static HOT: std::sync::OnceLock<Model> = std::sync::OnceLock::new();
        let hot = (library == Sysroot::Full)
            .then(|| HOT.get_or_init(Model::default))
            .and_then(Model::acquire);
        let pooled = hot.is_some();
        let shared = hot.or_else(|| source.session.model.acquire());
        let active = shared.clone().unwrap_or_default();
        let (mut db, ws) = {
            let mut state = active.0.lock().unwrap();
            let raw_db = state.db.take().unwrap_or_else(Model::init_db);
            if state.ws.is_none() {
                state.ws = Some(Arc::new(CrateWorkspaceData {
                    target: Err("virtual crate".into()),
                    toolchain: None,
                }));
            }
            (
                Lease {
                    session: shared,
                    db: Some(raw_db),
                },
                state.ws.as_ref().unwrap().clone(),
            )
        };
        let mut graph = CrateGraphBuilder::default();
        let mut ids = Vec::new();
        let mut caller_info = None;
        let mut originals = std::collections::HashMap::new();
        let mut inventory = Vec::new();
        let world = source.world.clone().unwrap_or_default();
        let mut roots_dirty = false;
        let mut missing_root = false;
        {
            let mut state = active.0.lock().unwrap();
            for (idx, unit) in units.iter().enumerate() {
                let edition = unit.edition;
                let library = idx.checked_sub(base).map(|i| libraries[i].2);
                let sysroot = library.is_some();
                let durability = if sysroot {
                    Durability::HIGH
                } else {
                    Durability::LOW
                };
                let root_key = (unit.world.clone(), unit.root.clone(), unit.kind, edition);
                let root_idx = state.root(root_key, sysroot);
                let root_id = SourceRootId(root_idx as u32);
                let mut unit_fids = Vec::new();
                let mut files = FileSet::default();
                let mut root = library.and_then(|_| {
                    state
                        .files
                        .get(&(root_id, unit.root.clone()))
                        .map(|(id, _)| *id)
                });
                let registered = root.is_some()
                    && library
                        .is_some_and(|files| state.roots[root_idx].members.len() >= files.len());
                let mut loaded = std::collections::HashSet::new();
                let mut dirty_texts = Vec::new();
                let mut register = |p: &VfsPath, text: &str, input: Option<&File>| {
                    if !loaded.insert(p.clone()) {
                        return;
                    }
                    let key = (root_id, p.clone());
                    let id = if let Some((existing, old)) = state.files.get_mut(&key) {
                        let fid = *existing;
                        if old.as_ref() != text {
                            *old = text.into();
                            dirty_texts.push((fid, old.clone()));
                        }
                        fid
                    } else {
                        let fid = state.unused.pop().unwrap_or_else(|| {
                            let id = FileId::from_raw(state.next_file);
                            state.next_file += 1;
                            id
                        });
                        let text = Arc::<str>::from(text);
                        state.files.insert(key, (fid, text.clone()));
                        db.set_file_source_root_with_durability(fid, root_id, durability);
                        dirty_texts.push((fid, text));
                        fid
                    };
                    unit_fids.push(id);
                    files.insert(id, p.clone());
                    let current = idx == 0 && unit.current.as_ref() == Some(p);
                    if let Some(f) = input {
                        originals.insert(
                            id,
                            (
                                if current { &source.module } else { &f.module }.clone(),
                                f.syntax.clone(),
                            ),
                        );
                    }
                    if current {
                        caller_info = Some((id, edition));
                    }
                    if p == &unit.root {
                        root = Some(id);
                    }
                };
                for file in &unit.files {
                    let text = file
                        .text
                        .clone()
                        .unwrap_or_else(|| file.syntax.to_string().into());
                    register(&file.path, &text, Some(file));
                }
                if !registered && let Some(files) = library {
                    for &(path, text) in files {
                        register(&VfsPath::new_virtual_path(format!("/{path}")), text, None);
                    }
                }
                if !registered && state.roots[root_idx].members != unit_fids {
                    state.roots[root_idx].members = unit_fids;
                    let sr = if sysroot {
                        SourceRoot::new_library(files)
                    } else {
                        SourceRoot::new_local(files)
                    };
                    db.set_source_root_with_durability(root_id, Arc::new(sr), durability);
                    roots_dirty = true;
                }
                for (fid, text) in dirty_texts {
                    db.set_file_text_with_durability(fid, &text, durability);
                }
                for feature in &unit.fixed {
                    world.require(&unit.world, format!("feature={feature:?}"));
                }
                inventory.push(Inventory::new(unit));
                let cfg = world.options(&unit.world);
                let origin = if sysroot {
                    CrateOrigin::Lang(base_db::LangCrateOrigin::from(unit.world.as_str()))
                } else {
                    CrateOrigin::Local {
                        repo: None,
                        name: None,
                    }
                };
                let Some(root) = root else {
                    missing_root = true;
                    break;
                };
                ids.push(graph.add_crate_root(
                    root,
                    edition,
                    None,
                    None,
                    cfg,
                    None,
                    Default::default(),
                    origin,
                    vec![],
                    unit.kind,
                    cwd.clone(),
                    ws.clone(),
                ));
            }
            if pooled {
                roots_dirty |= state.retire_files(&mut db, |id| originals.contains_key(&id));
            }
            if roots_dirty {
                let local_ids: Vec<_> = state
                    .roots
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.key.is_some() && !r.library)
                    .map(|(idx, _)| SourceRootId(idx as u32))
                    .collect();
                let lib_ids: Vec<_> = state
                    .roots
                    .iter()
                    .enumerate()
                    .filter(|(_, r)| r.library)
                    .map(|(idx, _)| SourceRootId(idx as u32))
                    .collect();
                base_db::LocalRoots::get(&*db)
                    .set_roots(&mut *db)
                    .to(local_ids.into_iter().collect());
                base_db::LibraryRoots::get(&*db)
                    .set_roots(&mut *db)
                    .to(lib_ids.into_iter().collect());
            }
        }
        if missing_root {
            return None;
        }
        for (i, u) in units.iter().enumerate() {
            for (alias, dep) in &u.deps {
                let target_world = units[*dep].world.as_str();
                let sysroot = matches!(target_world, "core" | "alloc" | "std");
                let prelude =
                    !sysroot || matches!(target_world, "core" | "std") || u.world == "std";
                graph
                    .add_dep(
                        ids[i],
                        base_db::DependencyBuilder::with_prelude(
                            base_db::CrateName::new(alias).ok()?,
                            ids[*dep],
                            prelude,
                            sysroot,
                        ),
                    )
                    .ok()?;
            }
        }
        let change = FileChange {
            roots: None,
            files_changed: Vec::new(),
            crate_graph: Some(graph),
        };
        let ids_map = change.apply(&mut *db)?;
        let crates: Vec<_> = ids.iter().map(|id| ids_map[id]).collect();
        for (i, &krate) in crates.iter().enumerate() {
            if matches!(units[i].world.as_str(), "core" | "alloc" | "std") {
                continue;
            }
            for (module, data) in crate_def_map(&*db, krate).modules() {
                let mut calls = data.scope.all_macro_calls().peekable();
                if calls.peek().is_none() {
                    continue;
                }
                let module = super::module_path(&db, module);
                for id in calls {
                    let file = hir_expand::HirFileId::from(id);
                    inventory[i].collect(&module, &[], file.parse_or_expand(&*db));
                }
            }
        }
        let (caller_id, caller_edition) = caller_info?;
        let caller = base_db::EditionedFileId::new(&*db, caller_id, caller_edition);
        let current = units[0]
            .files
            .iter()
            .find(|f| Some(&f.path) == units[0].current.as_ref())?;
        let scope = Scope::in_file(
            db,
            crates[0],
            caller,
            &owner,
            Some(world.clone()),
            current.positions.clone(),
        )?;
        Some(Self {
            library,
            scope,
            crates,
            caller,
            inventory,
            world,
            files: originals,
        })
    }
    pub(crate) fn for_source(source: &Source, site: &Location) -> EditResult<Option<Self>> {
        #[cfg(feature = "build")]
        let cargo = if let Some(input) = &source.input {
            let world = source.world.clone().unwrap_or_default();
            if let Some(context) = &world.site {
                Some(input.graph(source, &world, context)?)
            } else if world.discover(source)? {
                None
            } else {
                return Ok(None);
            }
        } else {
            None
        };
        #[cfg(not(feature = "build"))]
        let cargo = None;
        Ok(Self::new(
            source,
            site,
            super::inputs::assemble(source, cargo)?,
        ))
    }

    pub(crate) fn more_macro_sources(&self) {
        match self.library {
            crate::condition::Sysroot::None => self.world.request_macros(),
            crate::condition::Sysroot::Macros => {
                self.world.request_types();
            }
            crate::condition::Sysroot::Full => {}
        }
    }

    pub(crate) fn crate_macro(&self, origin: &Location, name: &str) -> Option<Location> {
        use hir_def::resolver::HasResolver;
        let db: &Db = &self.scope.db;
        let k = self.crates[self
            .inventory
            .iter()
            .position(|i| i.owner == origin.krate)?];
        let path = ModPath::from_segments(
            PathKind::DollarCrate(k),
            name.split("::").map(Name::new_root),
        );
        let def = crate_def_map(db, k)
            .root_module_id()
            .resolver(db)
            .resolve_path_as_macro_def(db, &path, None)?;
        self.macro_definition(def)
    }

    pub(crate) fn macro_at(&self, at: &Location, name: &str) -> Option<Location> {
        let db: &Db = &self.scope.db;
        self.observe(0, name, at, Some(Namespace::Macro));
        let path = import_path(db, name, at.edition)?;
        let scope = self
            .scope
            .context(
                self.scope.positions.model(at.range()),
                &Name::new_root(name.rsplit("::").next()?),
            )
            .and_then(|v| v.0);
        let resolver = resolver_for_scope(db, self.scope.owner?, scope);
        self.macro_definition(resolver.resolve_path_as_macro_def(db, &path, None)?)
    }

    pub fn binding(
        &self,
        parent: Option<hir_expand::MacroCallId>,
        original: bool,
        call: &ast::MacroCall,
        origin: &Location,
    ) -> Option<(Location, Option<hir_expand::MacroCallId>)> {
        use hir_def::resolver::HasResolver;
        use hir_expand::HirFileId;
        let db: &Db = &self.scope.db;
        let (_, map) = Body::with_source_map(db, self.scope.owner?);
        let id = if original {
            self.scope
                .source_call(call)
                .and_then(|call| self.scope.call_id(&call))
        } else {
            parent.and_then(|p| map.expansion(InFile::new(HirFileId::from(p), call)))
        };
        let text = crate::resolve::path_name(&call.path()?);
        let from = self
            .inventory
            .iter()
            .position(|u| u.owner == origin.krate)?;
        let mut origin = origin.clone();
        if original && origin.module.is_empty() {
            origin.module = self
                .files
                .get(&self.caller.file_id(db))
                .map(|(m, _)| m.clone())
                .unwrap_or_default();
        }
        self.observe(from, &text, &origin, Some(Namespace::Macro));
        let def = if let Some(id) = id {
            id.loc(db).def
        } else if let Some(tail) = text.strip_prefix("$crate::") {
            let krate = self.crates[from];
            let path = ModPath::from_segments(
                PathKind::DollarCrate(krate),
                tail.split("::").map(Name::new_root),
            );
            crate_def_map(db, krate)
                .root_module_id()
                .resolver(db)
                .resolve_path_as_macro_def(db, &path, None)?
        } else if original
            && text.contains("::")
            && call
                .syntax()
                .ancestors()
                .filter_map(ast::StmtList::cast)
                .all(|list| {
                    !list.syntax().children().any(|n| {
                        ast::Item::can_cast(n.kind()) || crate::symbol::statement_macro(n).is_some()
                    })
                })
        {
            // With no intervening block items a qualified macro path has the same binding in the enclosing module.
            let path = ModPath::from_src(db, call.path()?, &mut |_| {
                span::SyntaxContext::root(origin.edition)
            })?;
            self.scope
                .owner?
                .resolver(db)
                .resolve_path_as_macro_def(db, &path, None)?
        } else {
            return None;
        };
        Some((self.macro_definition(def)?, id))
    }

    fn macro_definition(&self, def: hir_expand::MacroDefId) -> Option<Location> {
        use hir_expand::MacroDefKind;
        let db: &Db = &self.scope.db;
        let ast_id = match def.kind {
            MacroDefKind::Declarative(a, _)
            | MacroDefKind::BuiltIn(a, _)
            | MacroDefKind::BuiltInEager(a, _) => a,
            _ => return None,
        };
        let index = self.crates.iter().position(|c| *c == def.krate)?;
        let node = ast_id.to_node(db);
        let actual = (ast_id.file_id.file_id() == Some(self.caller))
            .then(|| {
                super::at_range::<ast::Macro>(
                    &self.scope.original,
                    self.scope.positions.source(node.syntax().text_range())?,
                )
            })
            .flatten();
        let decl = actual.unwrap_or(node);
        let mut loc = Location::root(decl.syntax().ancestors().last()?, def.edition)
            .at(decl.syntax().clone());
        loc.krate = self.inventory[index].owner.clone();
        loc.module = self
            .files
            .get(&ast_id.file_id.original_file(db).file_id(db))
            .map(|(m, _)| m.clone())
            .unwrap_or_default();
        if !matches!(loc.krate.as_str(), "core" | "alloc" | "std") {
            loc.world = Some(self.world.clone());
            loc.available(&loc.node);
        }
        Some(loc)
    }
}

struct Inventory {
    owner: String,
    aliases: Vec<String>,
    edges: Vec<(String, usize)>,
    modules: std::collections::HashSet<String>,
    entries: Vec<Entry>,
    roots: Vec<(String, SyntaxNode, Vec<crate::condition::Predicate>)>,
}
struct Entry {
    module: String,
    file_guards: Vec<crate::condition::Predicate>,
    node: ra_ap_syntax::SyntaxNode,
    name: String,
    import: Option<String>,
    exported: bool,
    namespace: Option<Namespace>,
    local: Option<String>,
}
impl Inventory {
    fn new(unit: &Unit) -> Self {
        let mut modules = std::collections::HashSet::from([String::new()]);
        for file in &unit.files {
            let mut cur = file.module.as_str();
            while !cur.is_empty() {
                modules.insert(cur.to_owned());
                cur = cur.rsplit_once("::").map_or("", |(p, _)| p);
            }
        }
        let mut inventory = Self {
            owner: unit.world.clone(),
            aliases: unit.available.clone(),
            edges: unit.deps.clone(),
            modules,
            entries: Vec::new(),
            roots: Vec::new(),
        };
        if !matches!(unit.world.as_str(), "core" | "alloc" | "std") {
            for file in &unit.files {
                inventory.collect(&file.module, &file.conditions, file.syntax.clone());
            }
        }
        inventory
    }
    fn collect(&mut self, base: &str, guards: &[crate::condition::Predicate], root: SyntaxNode) {
        use ast::{HasAttrs, HasName};
        use ra_ap_syntax::SyntaxKind;
        self.roots
            .push((base.to_owned(), root.clone(), guards.to_vec()));
        for node in root.descendants() {
            if !matches!(
                node.kind(),
                SyntaxKind::MACRO_RULES
                    | SyntaxKind::MACRO_DEF
                    | SyntaxKind::EXTERN_CRATE
                    | SyntaxKind::USE_TREE
                    | SyntaxKind::MODULE
                    | SyntaxKind::STRUCT
                    | SyntaxKind::ENUM
                    | SyntaxKind::UNION
                    | SyntaxKind::TRAIT
                    | SyntaxKind::TYPE_ALIAS
                    | SyntaxKind::FN
                    | SyntaxKind::CONST
                    | SyntaxKind::STATIC
                    | SyntaxKind::VARIANT
            ) {
                continue;
            }
            if node.kind() == SyntaxKind::USE_TREE
                && ast::UseTree::cast(node.clone()).is_none_or(|u| u.use_tree_list().is_some())
            {
                continue;
            }
            let mut mods = node
                .ancestors()
                .skip(1)
                .filter_map(ast::Module::cast)
                .filter_map(|m| m.name())
                .map(|n| crate::resolve::ident(n.text()).to_owned())
                .collect::<Vec<_>>();
            mods.reverse();
            let module = std::iter::once(base.to_owned())
                .chain(mods)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("::");
            let (name, import, exported, namespace) =
                if let Some(m) = ast::Macro::cast(node.clone()) {
                    let Some(n) = m.name() else { continue };
                    (
                        n.to_string(),
                        None,
                        m.attrs()
                            .any(|a| a.simple_name().as_deref() == Some("macro_export")),
                        Some(Namespace::Macro),
                    )
                } else if let Some(ext) = ast::ExternCrate::cast(node.clone()) {
                    let Some(orig) = ext.name_ref() else { continue };
                    let alias = ext
                        .rename()
                        .and_then(|r| r.name())
                        .map_or_else(|| orig.to_string(), |n| n.to_string());
                    let target = if orig.text() == "self" {
                        "crate".into()
                    } else {
                        format!("::{orig}")
                    };
                    if ext
                        .attrs()
                        .any(|a| a.simple_name().as_deref() == Some("macro_use"))
                    {
                        self.entries.push(Entry {
                            module: String::new(),
                            file_guards: guards.to_vec(),
                            node: node.clone(),
                            name: "*".into(),
                            import: Some(target.clone()),
                            exported: false,
                            namespace: Some(Namespace::Macro),
                            local: None,
                        });
                    }
                    (alias, Some(target), false, Some(Namespace::Type))
                } else if let Some(u) = ast::UseTree::cast(node.clone())
                    && u.use_tree_list().is_none()
                {
                    let target = crate::resolve::import_path(&u);
                    let name = if u.star_token().is_some() {
                        "*".into()
                    } else {
                        u.rename()
                            .and_then(|r| r.name())
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| target.rsplit("::").next().unwrap_or("").into())
                    };
                    (name, Some(target), false, None)
                } else {
                    let namespace = match node.kind() {
                        SyntaxKind::MODULE
                        | SyntaxKind::STRUCT
                        | SyntaxKind::ENUM
                        | SyntaxKind::UNION
                        | SyntaxKind::TRAIT
                        | SyntaxKind::TYPE_ALIAS => Namespace::Type,
                        SyntaxKind::FN
                        | SyntaxKind::CONST
                        | SyntaxKind::STATIC
                        | SyntaxKind::VARIANT => Namespace::Value,
                        _ => continue,
                    };
                    let Some(name) = node.children().find_map(ast::Name::cast) else {
                        continue;
                    };
                    if let Some(m) = ast::Module::cast(node.clone())
                        && m.item_list().is_some()
                    {
                        let child = if module.is_empty() {
                            crate::resolve::ident(&name.to_string()).to_owned()
                        } else {
                            format!("{module}::{}", crate::resolve::ident(&name.to_string()))
                        };
                        self.modules.insert(child);
                    }
                    (name.to_string(), None, false, Some(namespace))
                };
            let local = node
                .ancestors()
                .skip(1)
                .find_map(ast::Fn::cast)
                .and_then(|f| f.name())
                .map(|n| n.to_string());
            self.entries.push(Entry {
                module,
                file_guards: guards.to_vec(),
                node,
                name,
                import,
                exported,
                namespace,
                local,
            });
        }
    }
}

type StepKey = (usize, String, String, String, Option<Namespace>);

struct Observer<'a> {
    graph: &'a CallGraph,
    macros: bool,
    steps: std::collections::HashMap<StepKey, Vec<(usize, String)>>,
    entries: std::collections::HashSet<(usize, usize, Option<Namespace>)>,
}

fn dedup_scopes(scopes: &mut Vec<(usize, String)>) {
    let mut seen = std::collections::HashSet::new();
    scopes.retain(|s| seen.insert(s.clone()));
}

impl<'a> Observer<'a> {
    fn new(graph: &'a CallGraph, namespace: Option<Namespace>) -> Self {
        Self {
            graph,
            macros: namespace == Some(Namespace::Macro),
            steps: Default::default(),
            entries: Default::default(),
        }
    }

    fn entry_active(&self, owner: &str, e: &Entry) -> bool {
        e.file_guards
            .iter()
            .all(|g| self.graph.world.enabled(owner, g))
            && e.node
                .ancestors()
                .all(|n| self.graph.world.active(owner, &n))
    }

    fn external_root(&self, unit: usize, ext: &str) -> Vec<(usize, String)> {
        let inv = &self.graph.inventory[unit];
        if inv.aliases.iter().any(|a| a == ext) {
            self.graph
                .world
                .requested
                .borrow_mut()
                .insert((inv.owner.clone(), ext.to_owned()));
        } else if crate::sysroot::CRATES
            .iter()
            .any(|(name, _, _)| *name == ext)
            && !inv
                .edges
                .iter()
                .any(|(alias, id)| alias == ext && self.graph.inventory[*id].owner != ext)
        {
            if self.macros {
                self.graph.world.request_macros();
            } else {
                self.graph.world.request_types();
            }
        }
        inv.edges
            .iter()
            .filter(|(a, _)| a == ext)
            .map(|(_, child)| (*child, String::new()))
            .collect()
    }

    fn observe_exported_macros(&self, unit: usize, name: &str) {
        if name == "*" {
            return;
        }
        let inv = &self.graph.inventory[unit];
        let target = crate::resolve::ident(name);
        for e in &inv.entries {
            if e.exported && crate::resolve::ident(&e.name) == target {
                let _ = self.entry_active(&inv.owner, e);
            }
        }
    }

    fn resolve_path(
        &mut self,
        unit: usize,
        scope_mod: &str,
        local_fn: Option<&str>,
        raw: &str,
        ns: Option<Namespace>,
    ) -> Vec<(usize, String)> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Vec::new();
        }
        if let Some(tail) = raw.strip_prefix("::") {
            let (ext, rest) = tail.split_once("::").unwrap_or((tail, ""));
            let scopes = self.external_root(unit, ext);
            if rest.is_empty() {
                return if ns.is_none_or(|n| n == Namespace::Type) {
                    scopes
                } else {
                    Vec::new()
                };
            }
            return self.walk_segments(scopes, rest, ns);
        }
        if matches!(raw, "crate" | "$crate") {
            return if ns.is_none_or(|n| n == Namespace::Type) {
                vec![(unit, String::new())]
            } else {
                Vec::new()
            };
        }
        if let Some(rest) = raw
            .strip_prefix("crate::")
            .or_else(|| raw.strip_prefix("$crate::"))
        {
            return self.walk_segments(vec![(unit, String::new())], rest, ns);
        }
        if raw == "self" {
            return if ns.is_none_or(|n| n == Namespace::Type) {
                vec![(unit, scope_mod.to_owned())]
            } else {
                Vec::new()
            };
        }
        if raw == "super" {
            let parent = scope_mod.rsplit_once("::").map_or("", |(p, _)| p);
            return if ns.is_none_or(|n| n == Namespace::Type) {
                vec![(unit, parent.to_owned())]
            } else {
                Vec::new()
            };
        }
        if raw.starts_with("self::") || raw.starts_with("super::") {
            let abs = crate::resolve::absolute(raw, scope_mod);
            if abs.is_empty() {
                return if ns.is_none_or(|n| n == Namespace::Type) {
                    vec![(unit, String::new())]
                } else {
                    Vec::new()
                };
            }
            return self.walk_segments(vec![(unit, String::new())], &abs, ns);
        }
        if let Some((head, rest)) = raw.split_once("::") {
            let mut scopes = self.external_root(unit, head);
            if let Some(f) = local_fn {
                scopes.extend(self.step(unit, scope_mod, Some(f), head, Some(Namespace::Type)));
            }
            scopes.extend(self.step(unit, scope_mod, None, head, Some(Namespace::Type)));
            if !scope_mod.is_empty() {
                scopes.extend(self.step(unit, "", None, head, Some(Namespace::Type)));
            }
            dedup_scopes(&mut scopes);
            return self.walk_segments(scopes, rest, ns);
        }
        let mut out = Vec::new();
        if raw != "*" && ns.is_none_or(|n| n == Namespace::Type) {
            out.extend(self.external_root(unit, raw));
        }
        if ns.is_none_or(|n| n == Namespace::Macro) {
            self.observe_exported_macros(unit, raw);
            if !scope_mod.is_empty() {
                out.extend(self.step(unit, "", None, raw, Some(Namespace::Macro)));
            }
        }
        if let Some(f) = local_fn {
            out.extend(self.step(unit, scope_mod, Some(f), raw, ns));
        }
        out.extend(self.step(unit, scope_mod, None, raw, ns));
        dedup_scopes(&mut out);
        out
    }

    fn walk_segments(
        &mut self,
        mut scopes: Vec<(usize, String)>,
        rest: &str,
        final_ns: Option<Namespace>,
    ) -> Vec<(usize, String)> {
        let segs: Vec<&str> = rest.split("::").filter(|s| !s.is_empty()).collect();
        let Some((&last, prefixes)) = segs.split_last() else {
            return scopes;
        };
        for &seg in prefixes {
            let mut next = Vec::new();
            for (u, m) in scopes {
                next.extend(self.step(u, &m, None, seg, Some(Namespace::Type)));
            }
            dedup_scopes(&mut next);
            scopes = next;
            if scopes.is_empty() {
                return Vec::new();
            }
        }
        let mut out = Vec::new();
        for (u, m) in scopes {
            if m.is_empty() && final_ns.is_none_or(|n| n == Namespace::Macro) {
                self.observe_exported_macros(u, last);
            }
            out.extend(self.step(u, &m, None, last, final_ns));
        }
        dedup_scopes(&mut out);
        out
    }

    fn step(
        &mut self,
        unit: usize,
        scope_mod: &str,
        local_fn: Option<&str>,
        seg: &str,
        ns: Option<Namespace>,
    ) -> Vec<(usize, String)> {
        let key = (
            unit,
            scope_mod.to_owned(),
            local_fn.unwrap_or("").to_owned(),
            seg.to_owned(),
            ns,
        );
        if let Some(cached) = self.steps.get(&key) {
            return cached.clone();
        }
        self.steps.insert(key.clone(), Vec::new());

        let inv = &self.graph.inventory[unit];
        let mut out = Vec::new();
        let mut explicit_type = false;

        let seg_id = crate::resolve::ident(seg);
        if local_fn.is_none() && seg != "*" && ns.is_none_or(|n| n == Namespace::Type) {
            let child = if scope_mod.is_empty() {
                seg_id.to_owned()
            } else {
                format!("{scope_mod}::{seg_id}")
            };
            if inv.modules.contains(&child) {
                let mut any_mod_decl = false;
                let mut active_mod_decl = false;
                for e in &inv.entries {
                    if e.module == scope_mod
                        && e.local.is_none()
                        && e.import.is_none()
                        && crate::resolve::ident(&e.name) == seg_id
                        && e.node.kind() == ra_ap_syntax::SyntaxKind::MODULE
                    {
                        any_mod_decl = true;
                        if self.entry_active(&inv.owner, e) {
                            active_mod_decl = true;
                        }
                    }
                }
                if !any_mod_decl || active_mod_decl {
                    explicit_type = true;
                    out.push((unit, child));
                }
            }
        }

        if seg != "*" {
            for e in &inv.entries {
                if e.module != scope_mod || e.local.as_deref() != local_fn || e.import.is_some() {
                    continue;
                }
                if crate::resolve::ident(&e.name) != seg_id {
                    continue;
                }
                if ns.is_some() && e.namespace != ns {
                    continue;
                }
                if self.entry_active(&inv.owner, e) && e.namespace == Some(Namespace::Type) {
                    explicit_type = true;
                    if let Some(ty) = ast::TypeAlias::cast(e.node.clone()).and_then(|a| a.ty()) {
                        for p in ty
                            .syntax()
                            .descendants()
                            .filter_map(ast::Path::cast)
                            .filter(|p| p.parent_path().is_none())
                        {
                            self.resolve_path(
                                unit,
                                scope_mod,
                                local_fn,
                                &crate::resolve::path_name(&p),
                                Some(Namespace::Type),
                            );
                        }
                    }
                }
            }
        }

        let use_indices: Vec<usize> = inv
            .entries
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| {
                (e.module == scope_mod && e.local.as_deref() == local_fn && e.import.is_some())
                    .then_some(idx)
            })
            .collect();

        for idx in use_indices {
            let e = &self.graph.inventory[unit].entries[idx];
            let owner = &self.graph.inventory[unit].owner;
            if let Some(en) = e.namespace
                && let Some(n) = ns
                && en != n
            {
                continue;
            }
            let Some(target) = e.import.clone() else {
                continue;
            };
            if e.name == "*" {
                if ns == Some(Namespace::Type) && explicit_type && seg != "*" {
                    continue;
                }
                if !self.entry_active(owner, e) {
                    continue;
                }
                let target_mods = if self.entries.insert((unit, idx, Some(Namespace::Type))) {
                    let mods = self.resolve_path(
                        unit,
                        scope_mod,
                        local_fn,
                        &target,
                        Some(Namespace::Type),
                    );
                    self.entries.remove(&(unit, idx, Some(Namespace::Type)));
                    mods
                } else {
                    Vec::new()
                };
                for (tu, tm) in target_mods {
                    if tm.is_empty() && ns.is_none_or(|n| n == Namespace::Macro) {
                        self.observe_exported_macros(tu, seg);
                    }
                    out.extend(self.step(tu, &tm, None, seg, ns));
                }
            } else if seg != "*" && crate::resolve::ident(&e.name) == seg_id {
                if ns == Some(Namespace::Type) && explicit_type {
                    continue;
                }
                if !self.entry_active(owner, e) || !self.entries.insert((unit, idx, ns)) {
                    continue;
                }
                let mods = self.resolve_path(unit, scope_mod, local_fn, &target, ns);
                self.entries.remove(&(unit, idx, ns));
                out.extend(mods);
            }
        }

        dedup_scopes(&mut out);
        self.steps.insert(key, out.clone());
        out
    }
}

impl CallGraph {
    fn observe(&self, from: usize, raw: &str, origin: &Location, namespace: Option<Namespace>) {
        use ast::HasName;
        let scope_mod = crate::resolve::module_path(origin);
        let local_fn = origin
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .and_then(|f| f.name())
            .map(|n| n.to_string());
        let mut obs = Observer::new(self, namespace);
        if raw == "*" {
            if let Some(f) = local_fn.as_deref() {
                obs.step(from, &scope_mod, Some(f), "*", namespace);
            }
            let mut cur = scope_mod.as_str();
            loop {
                obs.step(from, cur, None, "*", namespace);
                let Some((parent, _)) = cur.rsplit_once("::") else {
                    if !cur.is_empty() {
                        obs.step(from, "", None, "*", namespace);
                    }
                    break;
                };
                cur = parent;
            }
        } else {
            obs.resolve_path(from, &scope_mod, local_fn.as_deref(), raw, namespace);
        }
    }
}

fn import_path(db: &Db, text: &str, edition: ra_ap_syntax::Edition) -> Option<ModPath> {
    let root = crate::fragment::file(&format!("use {text};"), edition).ok()?;
    let path = crate::fragment::one::<ast::UseTree>(&root).ok()?.path()?;
    ModPath::from_src(db, path, &mut |_| span::SyntaxContext::root(edition))
}
