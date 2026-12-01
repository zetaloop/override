use super::*;
use crate::condition::Case;
use ra_ap_syntax::SyntaxNode;

#[derive(Clone, Debug)]
pub(crate) struct File {
    pub path: VfsPath,
    pub module: String,
    pub conditions: Vec<crate::condition::Predicate>,
    pub syntax: SyntaxNode,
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
    inventory: Vec<Inventory>,
    world: std::rc::Rc<Case>,
    pub(in crate::expand) scope: Scope,
    crates: Vec<base_db::Crate>,
    caller: base_db::EditionedFileId,
    modules: std::collections::HashMap<FileId, String>,
}

impl CallGraph {
    pub(in crate::expand) fn binding_names(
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

    pub fn new(source: &Source, site: &Location, units: &[Unit]) -> Option<Self> {
        let f = site.ancestors().into_iter().find_map(ast::Fn::cast)?;
        let mut db = Db::default();
        base_db::set_all_crates_with_durability(&mut db, [], Durability::HIGH);
        base_db::LibraryRoots::new(&db, Default::default());
        base_db::LocalRoots::new(&db, Default::default());
        hir_def::set_expand_proc_attr_macros(&mut db, false);
        let ws = Arc::new(CrateWorkspaceData {
            target: Err("virtual crate".into()),
            toolchain: None,
        });
        let cwd = Arc::new(base_db::AbsPathBuf::assert_utf8(
            std::env::current_dir().ok()?,
        ));
        let mut change = FileChange::default();
        let mut graph = CrateGraphBuilder::default();
        let mut roots = Vec::new();
        let mut ids = Vec::new();
        let mut next = 0;
        let mut caller = None;
        let mut modules = std::collections::HashMap::new();
        let mut inventory = Vec::new();
        let world = source.world.clone().unwrap_or_default();
        for (idx, unit) in units.iter().enumerate() {
            let edition = unit.edition;
            let mut files = FileSet::default();
            let mut root = None;
            let mut loaded = std::collections::HashSet::new();
            for file in &unit.files {
                let p = &file.path;
                if !loaded.insert(p) {
                    continue;
                }
                let id = FileId::from_raw(next);
                next += 1;
                modules.insert(id, file.module.clone());
                files.insert(id, p.clone());
                let current = idx == 0 && unit.current.as_ref() == Some(p);
                change.change_file(id, Some(file.syntax.to_string()));
                if current {
                    caller = Some(base_db::EditionedFileId::new(&db, id, edition));
                    if idx == 0 {
                        modules.insert(id, source.module.clone());
                    }
                }
                if p == &unit.root {
                    root = Some(id);
                }
            }
            for feature in &unit.fixed {
                world.require(&unit.world, format!("feature={feature:?}"));
            }
            inventory.push(Inventory::new(unit));
            let cfg = world.options(&unit.world);
            roots.push(SourceRoot::new_local(files));
            ids.push(graph.add_crate_root(
                root?,
                edition,
                None,
                None,
                cfg,
                None,
                Default::default(),
                CrateOrigin::Local {
                    repo: None,
                    name: None,
                },
                vec![],
                unit.kind,
                cwd.clone(),
                ws.clone(),
            ));
        }
        for (i, u) in units.iter().enumerate() {
            for (alias, dep) in &u.deps {
                graph
                    .add_dep(
                        ids[i],
                        base_db::DependencyBuilder::new(
                            base_db::CrateName::new(alias).ok()?,
                            ids[*dep],
                        ),
                    )
                    .ok()?;
            }
        }
        change.set_roots(roots);
        change.set_crate_graph(graph);
        let ids_map = change.apply(&mut db)?;
        let crates: Vec<_> = ids.iter().map(|id| ids_map[id]).collect();
        for (i, &krate) in crates.iter().enumerate() {
            for (module, data) in crate_def_map(&db, krate).modules() {
                let mut calls = data.scope.all_macro_calls().peekable();
                if calls.peek().is_none() {
                    continue;
                }
                let module = super::module_path(&db, module);
                for id in calls {
                    let file = hir_expand::HirFileId::from(id);
                    inventory[i].collect(&module, &[], file.parse_or_expand(&db));
                }
            }
        }
        let caller = caller?;
        let scope = Scope::in_file(
            db,
            crates[0],
            caller,
            &site.at(f.syntax().clone()),
            Some(world.clone()),
        )?;
        Some(Self {
            scope,
            crates,
            caller,
            inventory,
            world,
            modules,
        })
    }
    pub(crate) fn for_source(source: &Source, site: &Location) -> EditResult<Option<Self>> {
        #[cfg(feature = "build")]
        if let Some(input) = &source.input {
            let world = source.world.clone().unwrap_or_default();
            if let Some(context) = &world.site {
                let units = input.graph(source, &world, context)?;
                return Ok(Self::new(source, site, &units));
            }
            if !world.discover(source)? {
                return Ok(None);
            }
        }
        let mut units = Vec::new();
        let mut ids = std::collections::HashMap::new();
        fn add(
            src: &Source,
            units: &mut Vec<Unit>,
            ids: &mut std::collections::HashMap<*const Source, usize>,
        ) -> usize {
            if let Some(&i) = ids.get(&(src as *const Source)) {
                return i;
            }
            let i = units.len();
            ids.insert(src as *const Source, i);
            let mut files = Vec::new();
            let mut root = None;
            for loc in src.roots() {
                let p = VfsPath::new_virtual_path(if loc.module.is_empty() {
                    format!("/{i}/lib.rs")
                } else {
                    format!("/{i}/{}.rs", loc.module.replace("::", "/"))
                });
                if loc.module.is_empty() {
                    root = Some(p.clone());
                }
                files.push(File {
                    path: p,
                    module: loc.module,
                    conditions: Vec::new(),
                    syntax: loc.root,
                });
            }
            let current = files[0].path.clone();
            let root = root.unwrap_or_else(|| current.clone());
            units.push(Unit {
                files,
                root,
                kind: TargetKind::Lib {
                    is_proc_macro: false,
                },
                edition: src.edition(),
                world: if i == 0 {
                    String::new()
                } else {
                    format!("memory:{i}")
                },
                available: Vec::new(),
                fixed: Vec::new(),
                deps: Vec::new(),
                current: (i == 0).then_some(current),
            });
            for (alias, dep) in &src.dependencies {
                let j = add(dep, units, ids);
                units[i].deps.push((alias.clone(), j));
            }
            i
        }
        add(source, &mut units, &mut ids);
        Ok(Self::new(source, site, &units))
    }

    pub fn binding(
        &self,
        parent: Option<hir_expand::MacroCallId>,
        original: bool,
        call: &ast::MacroCall,
        origin: &Location,
    ) -> Option<(crate::symbol::Binding, Option<hir_expand::MacroCallId>)> {
        use hir_def::resolver::HasResolver;
        use hir_expand::{HirFileId, MacroDefKind};
        let db = &self.scope.db;
        let (_, map) = Body::with_source_map(db, self.scope.owner);
        let id = if original {
            self.scope.call_id(call)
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
                .modules
                .get(&self.caller.file_id(db))
                .cloned()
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
                .owner
                .resolver(db)
                .resolve_path_as_macro_def(db, &path, None)?
        } else {
            return None;
        };
        let ast_id = match def.kind {
            MacroDefKind::Declarative(a, _)
            | MacroDefKind::BuiltIn(a, _)
            | MacroDefKind::BuiltInEager(a, _) => a,
            _ => return None,
        };
        let decl = ast_id.to_node(db);
        let index = self.crates.iter().position(|c| *c == def.krate)?;
        let mut loc = Location::root(ast_id.file_id.parse_or_expand(db), def.edition)
            .at(decl.syntax().clone());
        loc.krate = self.inventory[index].owner.clone();
        loc.module = self
            .modules
            .get(&ast_id.file_id.original_file(db).file_id(db))
            .cloned()
            .unwrap_or_default();
        loc.world = Some(self.world.clone());
        loc.available(&loc.node);
        Some((loc.into(), id))
    }
}

struct Inventory {
    owner: String,
    aliases: Vec<String>,
    edges: Vec<(String, usize)>,
    entries: Vec<Entry>,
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
        let mut inventory = Self {
            owner: unit.world.clone(),
            aliases: unit.available.clone(),
            edges: unit.deps.clone(),
            entries: Vec::new(),
        };
        for file in &unit.files {
            inventory.collect(&file.module, &file.conditions, file.syntax.clone());
        }
        inventory
    }
    fn collect(&mut self, base: &str, guards: &[crate::condition::Predicate], root: SyntaxNode) {
        use ast::{HasAttrs, HasName};
        use ra_ap_syntax::SyntaxKind;
        for node in root.descendants() {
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
                        SyntaxKind::STRUCT
                        | SyntaxKind::ENUM
                        | SyntaxKind::UNION
                        | SyntaxKind::TRAIT
                        | SyntaxKind::TYPE_ALIAS => Namespace::Type,
                        SyntaxKind::CONST | SyntaxKind::STATIC | SyntaxKind::VARIANT => {
                            Namespace::Value
                        }
                        _ => continue,
                    };
                    let Some(name) = node.children().find_map(ast::Name::cast) else {
                        continue;
                    };
                    (name.to_string(), None, false, Some(namespace))
                };
            let mut mods = node
                .ancestors()
                .filter_map(ast::Module::cast)
                .filter_map(|m| m.name())
                .map(|n| n.to_string())
                .collect::<Vec<_>>();
            mods.reverse();
            let module = std::iter::once(base.to_owned())
                .chain(mods)
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("::");
            let local = node
                .ancestors()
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
impl CallGraph {
    pub(crate) fn excludes_globs(
        &self,
        origin: &Location,
        name: &str,
        namespace: Namespace,
        globs: &[ast::UseTree],
    ) -> bool {
        if globs.is_empty() || !origin.krate.is_empty() {
            return false;
        }
        self.observe(0, name, origin, Some(namespace));
        let symbol = Name::new_root(name);
        let scope = self
            .scope
            .context(origin.range(), &symbol)
            .and_then(|(scope, _)| scope);
        let db = &self.scope.db;
        let resolver = resolver_for_scope(db, self.scope.owner, scope);
        globs.iter().all(|u| {
            let Ok(path) = crate::fragment::path(&crate::symbol::import_target(u), origin.edition)
            else {
                return false;
            };
            ModPath::from_src(db, path, &mut |_| span::SyntaxContext::root(origin.edition))
                .is_some_and(|p| {
                    let Some(TypeNs::ModuleId(module)) = resolver.resolve_path_in_type_ns_fully(
                        db,
                        &Path::from_known_path_with_no_generic(p),
                    ) else {
                        return false;
                    };
                    let member = module.def_map(db)[module].scope.get(&symbol);
                    match namespace {
                        Namespace::Macro => member.macros.is_none(),
                        Namespace::Type => member.types.is_none(),
                        Namespace::Value => member.values.is_none(),
                    }
                })
        })
    }

    fn observe(&self, from: usize, raw: &str, origin: &Location, namespace: Option<Namespace>) {
        use ast::HasName;
        let function = origin
            .ancestors()
            .into_iter()
            .find_map(ast::Fn::cast)
            .and_then(|f| f.name())
            .map(|n| n.to_string());
        let mut work = vec![(from, raw.to_owned())];
        if !raw.starts_with('$') && !raw.starts_with("::") {
            work.push((
                from,
                format!(
                    "crate::{}",
                    crate::resolve::absolute(raw, &crate::resolve::module_path(origin))
                ),
            ));
        }
        let mut seen = std::collections::HashSet::new();
        while let Some((i, path)) = work.pop() {
            if !seen.insert((i, path.clone())) {
                continue;
            }
            let inventory = &self.inventory[i];
            let path = path.trim_start_matches("::");
            let rooted = path.starts_with("crate::") || path.starts_with("$crate::");
            let path = path
                .strip_prefix("crate::")
                .or_else(|| path.strip_prefix("$crate::"))
                .unwrap_or(path);
            let (head, rest) = path.split_once("::").unwrap_or((path, ""));
            if !rooted && inventory.aliases.iter().any(|a| a == head) {
                self.world
                    .requested
                    .borrow_mut()
                    .insert((inventory.owner.clone(), head.into()));
            }
            if !rooted
                && let Some((_, child)) = inventory.edges.iter().find(|(a, _)| a == head)
                && !rest.is_empty()
            {
                work.push((*child, rest.into()));
            }
            let (module, member) = path.rsplit_once("::").unwrap_or(("", path));
            for e in &inventory.entries {
                if e.namespace.is_some() && e.namespace != namespace {
                    continue;
                }
                let export = module.is_empty() && e.exported && e.name == member;
                if !export && e.local.is_some() && (i != from || e.local != function) {
                    continue;
                }
                let matched = e.module == module && (e.name == member || e.name == "*");
                let prefix = e.module.is_empty() && !rest.is_empty() && e.name == head;
                if !export && !matched && !prefix {
                    continue;
                }
                if !e
                    .file_guards
                    .iter()
                    .all(|g| self.world.enabled(&inventory.owner, g))
                    || !e
                        .node
                        .ancestors()
                        .all(|n| self.world.active(&inventory.owner, &n))
                {
                    continue;
                }
                if let Some(target) = &e.import {
                    let target = if target.starts_with("self::") || target.starts_with("super::") {
                        format!("crate::{}", crate::resolve::absolute(target, &e.module))
                    } else {
                        target.clone()
                    };
                    let next = if e.name == "*" {
                        format!("{target}::{member}")
                    } else if prefix {
                        format!("{target}::{rest}")
                    } else {
                        target
                    };
                    work.push((i, next));
                }
            }
        }
    }
}
