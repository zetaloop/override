use super::*;
use hir::{AsAssocItem, ItemInNs, Module, ModuleDef, Semantics};
use hir_def::{
    find_path::{FindPathConfig, PrefixKind},
    resolver::HasResolver,
};
use ra_ap_syntax::ast::HasVisibility;

fn items(
    db: &Db,
    module: Module,
    path: &ast::Path,
    edition: ra_ap_syntax::Edition,
) -> Vec<ItemInNs> {
    let Some(path) = ModPath::from_src(db, path.clone(), &mut |_| {
        span::SyntaxContext::root(edition)
    }) else {
        return Vec::new();
    };
    hir_def::ModuleId::from(module)
        .resolver(db)
        .resolve_module_path_in_items(db, &path)
        .iter_items()
        .map(|(i, _)| i.into())
        .collect()
}

fn namespace(i: ItemInNs) -> Namespace {
    match i {
        ItemInNs::Types(_) => Namespace::Type,
        ItemInNs::Values(_) => Namespace::Value,
        ItemInNs::Macros(_) => Namespace::Macro,
    }
}

impl CallGraph {
    pub(crate) fn redirect_import(
        &self,
        at: &Location,
        selection: &Location,
        target: &Location,
        new: &ast::Path,
    ) -> EditResult<Option<Vec<String>>> {
        let tree = ast::UseTree::cast(at.node.clone()).unwrap();
        let path = crate::resolve::import_path(&tree);
        self.observe(0, &path, at, None);
        let db: &Db = &self.scope.db;
        hir::attach_db(db, || {
            let sema = Semantics::new(db);
            let root = sema.parse_or_expand(self.scope.file);
            let Some(u) = super::super::in_source::<ast::UseTree>(
                &sema,
                &root,
                self.scope.positions.model(at.range()),
            ) else {
                return Ok(None);
            };
            let Some(scope) = sema.scope(u.syntax()) else {
                return Ok(None);
            };
            let module = scope.module();
            let mut old = items(
                db,
                module,
                &crate::fragment::path(&path, at.edition)?,
                at.edition,
            );
            let type_only = u
                .path()
                .and_then(|p| p.segment())
                .is_some_and(|s| s.kind() == Some(ast::PathSegmentKind::SelfKw));
            if type_only {
                old.retain(|i| matches!(i, ItemInNs::Types(_)));
            }
            let (matched, other): (Vec<_>, Vec<_>) = old.into_iter().partition(|&i| {
                self.definition(&sema, i.into_module_def(), at)
                    .is_some_and(|d| {
                        d.krate == target.krate && d.module == target.module && d.same(target)
                    })
            });
            if matched.is_empty() {
                return Ok(None);
            }
            let import = u.syntax().ancestors().find_map(ast::Use::cast).unwrap();
            let parent = import.syntax().parent().unwrap();
            let private = import.visibility().is_none();
            let mut scopes = vec![parent.clone()];
            let mut complete = true;
            if private && !other.is_empty() {
                let mut index = 0;
                while let Some(scope) = scopes.get(index).cloned() {
                    for child in scope
                        .descendants()
                        .filter_map(ast::Module::cast)
                        .filter(|m| m.semicolon_token().is_some() && at.available(m.syntax()))
                    {
                        if let Some(file) =
                            sema.to_def(&child).and_then(|m| m.as_source_file_id(db))
                        {
                            let syntax = sema.parse(file).syntax().clone();
                            if !scopes.contains(&syntax) {
                                scopes.push(syntax);
                            }
                        } else {
                            complete = false;
                        }
                    }
                    index += 1;
                }
            }
            let local = private
                && complete
                && scopes.len() == 1
                && selection.range().contains_range(
                    self.scope
                        .positions
                        .source(parent.text_range())
                        .unwrap_or(parent.text_range()),
                );
            self.observe(0, &crate::resolve::path_name(new), at, None);
            let mut replacement = items(db, module, new, at.edition);
            let alias = u.rename().map_or_else(
                || path.rsplit("::").next().unwrap().to_owned(),
                |r| r.name().map_or_else(|| "_".into(), |n| n.to_string()),
            );
            let kept: Vec<_> = other
                .iter()
                .copied()
                .filter(|&i| {
                    !private
                        || !complete
                        || scopes
                            .iter()
                            .any(|s| Self::used_import(&sema, at, s, &u, i))
                })
                .collect();
            let member = |slot| matched.iter().any(|&i| namespace(i) == slot);
            let desired: Vec<_> = replacement
                .iter()
                .copied()
                .filter(|&i| member(namespace(i)))
                .map(ItemInNs::into_module_def)
                .collect();
            let shadow = hir_def::ModuleId::from(module);
            let bound = shadow.def_map(db)[shadow]
                .scope
                .get(&Name::new_root(crate::resolve::ident(&alias)));
            let conflicts = |new: ItemInNs| {
                let ns = namespace(new);
                kept.iter().any(|&i| namespace(i) == ns && i != new)
                    || !member(ns)
                        && !kept.contains(&new)
                        && (!private && !desired.contains(&new.into_module_def())
                            || bound
                                .iter_items()
                                .map(|(i, _)| ItemInNs::from(i))
                                .any(|i| namespace(i) == ns && i != new && !other.contains(&i)))
            };
            let mut path_new = new.to_string();
            if (type_only || replacement.iter().copied().any(conflicts))
                && matched.iter().all(|i| matches!(i, ItemInNs::Types(_)))
                && replacement.iter().any(|i| {
                    matches!(
                        i,
                        ItemInNs::Types(
                            ModuleDef::Module(_)
                                | ModuleDef::Trait(_)
                                | ModuleDef::Adt(hir::Adt::Enum(_))
                        )
                    )
                })
            {
                replacement.retain(|i| matches!(i, ItemInNs::Types(_)));
                path_new.push_str("::self");
            }
            let error = || {
                format!(
                    "`{import}` at {:?} cannot redirect `{path}` to `{new}` without changing another namespace",
                    at.range()
                )
            };
            if replacement.iter().copied().any(conflicts) {
                if local && !kept.is_empty() {
                    return Ok(None);
                }
                return Err(error().into());
            }
            let mut paths = vec![path_new];
            for &item in &kept {
                if replacement.contains(&item) {
                    continue;
                }
                let Some(path) = separate_path(&sema, module, item, &kept, at.edition) else {
                    if local {
                        return Ok(None);
                    }
                    return Err(error().into());
                };
                if !paths.contains(&path) {
                    paths.push(path);
                }
            }
            Ok(Some(paths))
        })
    }

    fn used_import(
        sema: &Semantics<'_, Db>,
        at: &Location,
        parent: &SyntaxNode,
        leaf: &ast::UseTree,
        wanted: ItemInNs,
    ) -> bool {
        let expected = wanted.into_module_def();
        let db = sema.db;
        for n in parent.descendants() {
            if n.ancestors().any(|p| p == *leaf.syntax()) {
                continue;
            }
            if let Some(p) = ast::Path::cast(n.clone()) {
                let text = if let Some(u) = p.syntax().parent().and_then(ast::UseTree::cast) {
                    if u.use_tree_list().is_some()
                        || !u
                            .syntax()
                            .ancestors()
                            .find_map(ast::Use::cast)
                            .is_some_and(|u| u.visibility().is_some())
                    {
                        continue;
                    }
                    crate::resolve::import_path(&u)
                } else {
                    if sema.resolve_path(&p) != Some(hir::PathResolution::Def(expected)) {
                        continue;
                    }
                    crate::resolve::path_name(&p)
                };
                if through(sema, &n, &text, wanted, leaf, at.edition) && at.available(&n) {
                    return true;
                }
            } else if let ItemInNs::Macros(m) = wanted
                && let Some(attr) = ast::Attr::cast(n.clone())
                && let Some(meta) = attr.meta()
                && let Some((_, args)) = meta.as_simple_call()
            {
                let args = args.to_string();
                let Some(args) = args.get(1..args.len().saturating_sub(1)) else {
                    continue;
                };
                if args
                    .split(',')
                    .any(|s| through(sema, &n, s.trim(), wanted, leaf, at.edition))
                    && at.available(&n)
                {
                    if let Some(case) = &at.world {
                        case.sysroot.set(true);
                    }
                    if sema
                        .resolve_derive_macro(&meta)
                        .is_some_and(|ms| ms.contains(&Some(m)))
                    {
                        return true;
                    }
                }
            } else if let ModuleDef::Trait(tr) = expected
                && let Some(c) = ast::MethodCallExpr::cast(n.clone())
                && sema
                    .resolve_method_call(&c)
                    .and_then(|f| f.as_assoc_item(db)?.container_or_implemented_trait(db))
                    == Some(tr)
                && at.available(&n)
            {
                return true;
            }
        }
        false
    }
}

fn through(
    sema: &Semantics<'_, Db>,
    at: &SyntaxNode,
    text: &str,
    wanted: ItemInNs,
    leaf: &ast::UseTree,
    edition: ra_ap_syntax::Edition,
) -> bool {
    let db = sema.db;
    let mut path = text.to_owned();
    let mut node = at.clone();
    let mut seen = std::collections::HashSet::new();
    loop {
        let Some(scope) = sema.scope(&node) else {
            return false;
        };
        let Ok(p) = crate::fragment::path(&path, edition) else {
            return false;
        };
        let Some(p) = ModPath::from_src(db, p, &mut |_| span::SyntaxContext::root(edition)) else {
            return false;
        };
        let module = hir_def::ModuleId::from(scope.module());
        let items = module.resolver(db).resolve_module_path_in_items(db, &p);
        let Some(id) = items
            .iter_items()
            .find(|(i, _)| ItemInNs::from(*i) == wanted)
            .and_then(|(_, i)| i?.import_or_glob())
        else {
            return false;
        };
        if !seen.insert(id) {
            return false;
        }
        let (u, i) = match id {
            ImportOrGlob::Import(i) => (i.use_, i.idx),
            ImportOrGlob::Glob(i) => (i.use_, i.idx),
        };
        let src = u.child_source(db);
        let Some(u) = super::super::at_range::<ast::UseTree>(
            &sema.parse_or_expand(src.file_id),
            src.value[i].syntax().text_range(),
        ) else {
            return false;
        };
        if &u == leaf {
            return true;
        }
        let origin = crate::resolve::import_path(&u);
        path = if u.star_token().is_some() {
            format!("{origin}::{}", path.rsplit("::").next().unwrap_or(&path))
        } else {
            origin
        };
        node = u.syntax().clone();
    }
}

fn separate_path(
    sema: &Semantics<'_, Db>,
    from: Module,
    item: ItemInNs,
    allowed: &[ItemInNs],
    edition: ra_ap_syntax::Edition,
) -> Option<String> {
    let db = sema.db;
    let cfg = FindPathConfig {
        prefer_no_std: false,
        prefer_prelude: false,
        prefer_absolute: true,
        allow_unstable: false,
    };
    let check = |text: String| {
        let p = crate::fragment::path(&text, edition).ok()?;
        let targets = items(db, from, &p, edition);
        (targets.contains(&item) && targets.iter().all(|i| allowed.contains(i))).then_some(text)
    };
    let path = |i| {
        from.find_use_path(db, i, PrefixKind::ByCrate, cfg)
            .map(|p| p.display(db, edition).to_string())
    };
    if let Some(p) = path(item).and_then(&check) {
        return Some(p);
    }
    let def = item.into_module_def();
    let owner = def.module(db)?;
    let at = |m: Module, name: Name| {
        let p = path(ItemInNs::Types(m.into()))?;
        check(format!("{p}::{}", name.display(db, edition)))
    };
    if let Some(p) = at(owner, def.name(db)?) {
        return Some(p);
    }
    let krate = from.krate(db);
    let id = item.try_into().ok()?;
    for k in std::iter::once(krate).chain(krate.dependencies(db).into_iter().map(|d| d.krate)) {
        if k != owner.krate(db)
            && !k
                .base()
                .transitive_deps(db)
                .contains(&owner.krate(db).base())
        {
            continue;
        }
        let exports = hir_def::import_map::ImportMap::of(db, k.into());
        if let Some(found) = exports
            .import_info_for(id)
            .into_iter()
            .flatten()
            .find_map(|e| at(e.container.into(), e.name.clone()))
        {
            return Some(found);
        }
    }
    None
}
