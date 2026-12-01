pub(crate) use super::scope::Session;
use super::scope::{File, Unit};
use crate::condition::{Case, Predicate};
use crate::{Result, Source};
use base_db::{AbsPathBuf, VfsPath};
use cargo_metadata::{DependencyKind, Target};
use ra_ap_syntax::{
    AstNode, Edition, SyntaxNode, ast,
    ast::{HasAttrs, HasName},
};
use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::sources::Input;

#[derive(Debug)]
pub(crate) struct Site {
    pub target: Target,
    pub edition: Edition,
    pub module: String,
    pub conditions: Predicate,
    file: VfsPath,
    pub(crate) files: Rc<[File]>,
}

impl PartialEq for Site {
    fn eq(&self, other: &Self) -> bool {
        self.target == other.target && self.module == other.module && self.file == other.file
    }
}

impl fmt::Display for Site {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} `{}`",
            self.target
                .kind
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("/"),
            self.target.name
        )?;
        if !self.module.is_empty() {
            write!(f, " (crate::{})", self.module)?;
        }
        Ok(())
    }
}

impl Input {
    pub fn sites(&self, source: &Source) -> Result<Vec<Rc<Site>>> {
        let mut sites = Vec::new();
        let edited = fs::canonicalize(self.directory.join(&self.file))?;
        for target in self
            .target
            .as_ref()
            .map_or(self.package.data().targets.as_slice(), std::slice::from_ref)
        {
            let root = target
                .src_path
                .as_std_path()
                .strip_prefix(self.package.directory())?;
            if !self.directory.join(root).try_exists()? {
                continue;
            }
            let edition = crate::package::edition(target.edition)?;
            let files: Rc<[File]> = Modules::load(
                &self.directory,
                root,
                edition,
                Some((&edited, source)),
                &self.session,
            )?
            .into();
            let mut routes = BTreeMap::<_, Vec<Predicate>>::new();
            for file in files.iter().filter(|f| f.syntax == source.root) {
                if source.module.is_empty() || source.module == file.module {
                    routes
                        .entry((file.path.clone(), file.module.clone()))
                        .or_default()
                        .push(Predicate::All(file.conditions.clone()));
                }
            }
            sites.extend(routes.into_iter().map(|((file, module), routes)| {
                Rc::new(Site {
                    target: target.clone(),
                    edition,
                    file,
                    module,
                    conditions: Predicate::Any(routes),
                    files: files.clone(),
                })
            }));
        }
        Ok(sites)
    }

    pub fn graph(&self, src: &Source, world: &Case, site: &Site) -> Result<Vec<Unit>> {
        let target = &site.target;
        let mut units = Vec::new();
        let mut seen = BTreeMap::new();
        let mut pending = vec![(
            self.package.clone(),
            target.clone(),
            target.is_custom_build() || target.is_proc_macro(),
            self.directory.clone(),
            Vec::<String>::new(),
        )];
        while let Some((pkg, target, host, dir, required)) = pending.pop() {
            let key = (
                pkg.data().id.repr.clone(),
                target.kind.clone(),
                target.name.clone(),
                host,
            );
            let (id, existing) = seen.get(&key).map_or((units.len(), false), |&n| (n, true));
            let root = target
                .src_path
                .as_std_path()
                .strip_prefix(pkg.directory())?;
            let unit = if id == 0 {
                String::new()
            } else {
                format!(
                    "{}:{:?}:{}:{}",
                    pkg.data().id,
                    target.kind,
                    target.name,
                    if host { "host" } else { "target" }
                )
            };
            if !existing {
                let edition = crate::package::edition(target.edition)?;
                let files = if id == 0 {
                    let mut files = site.files.to_vec();
                    for file in files.iter_mut().filter(|f| f.path == site.file) {
                        file.syntax = src.root.clone();
                        file.text = None;
                    }
                    files
                } else {
                    Modules::load(&dir, root, edition, None, &self.session)?
                };
                let kind = if target.is_custom_build() {
                    base_db::TargetKind::BuildScript
                } else if target.is_bin() {
                    base_db::TargetKind::Bin
                } else if target.is_example() {
                    base_db::TargetKind::Example
                } else if target.is_test() {
                    base_db::TargetKind::Test
                } else if target.is_bench() {
                    base_db::TargetKind::Bench
                } else {
                    base_db::TargetKind::Lib {
                        is_proc_macro: target.is_proc_macro(),
                    }
                };
                units.push((
                    Unit {
                        files,
                        kind,
                        root: AbsPathBuf::assert_utf8(dir.join(root)).into(),
                        edition,
                        world: unit.clone(),
                        available: Vec::new(),
                        fixed: Vec::new(),
                        deps: Vec::new(),
                        current: (id == 0).then(|| site.file.clone()),
                    },
                    Vec::new(),
                ));
                seen.insert(key, id);
            }
            let previous = units[id].0.fixed.len();
            let mut work = required;
            work.extend(
                pkg.data()
                    .features
                    .keys()
                    .filter(|k| {
                        world.facts.get(&(unit.clone(), format!("feature={k:?}"))) == Some(&true)
                    })
                    .cloned(),
            );
            while let Some(feature) = work.pop() {
                if units[id].0.fixed.contains(&feature) {
                    continue;
                }
                if let Some(fs) = pkg.data().features.get(&feature) {
                    work.extend(
                        fs.iter()
                            .filter(|v| pkg.data().features.contains_key(*v))
                            .cloned(),
                    );
                }
                world.require(&unit, format!("feature={feature:?}"));
                units[id].0.fixed.push(feature);
            }
            if existing && previous == units[id].0.fixed.len() {
                continue;
            }
            let mut edges = Vec::new();
            let mut available = Vec::new();
            for dep in &pkg.data().dependencies {
                let appropriate = if target.is_custom_build() {
                    dep.kind == DependencyKind::Build
                } else {
                    dep.kind == DependencyKind::Normal
                        || dep.kind == DependencyKind::Development
                            && (target.is_test() || target.is_example() || target.is_bench())
                };
                if !appropriate {
                    continue;
                }
                let alias = dep.rename.as_ref().unwrap_or(&dep.name);
                let p = pkg.resolved_dependency(dep)?;
                let extern_name = dep
                    .rename
                    .clone()
                    .or_else(|| p.as_ref()?.library().ok().map(|t| t.name.clone()))
                    .unwrap_or_else(|| dep.name.clone())
                    .replace('-', "_");
                available.push(extern_name.clone());
                if !world
                    .requested
                    .borrow()
                    .contains(&(unit.clone(), extern_name.clone()))
                {
                    continue;
                }
                let condition = dep.target.as_ref().map(ToString::to_string);
                if let Some(c) = &condition {
                    let atom =
                        if let Some(p) = c.strip_prefix("cfg(").and_then(|x| x.strip_suffix(')')) {
                            p.to_owned()
                        } else {
                            format!("target_triple = {c:?}")
                        };
                    if !world.enabled(
                        if host { "host target" } else { "target" },
                        &Predicate::parse(&atom, src.edition)?,
                    ) {
                        continue;
                    }
                }
                if dep.optional {
                    let activates = |f: &String| {
                        f == &format!("dep:{alias}")
                            || f.strip_prefix(&format!("{alias}/")).is_some()
                    };
                    let switches = pkg
                        .data()
                        .features
                        .iter()
                        .filter(|(_, fs)| fs.iter().any(activates))
                        .map(|(k, _)| format!("feature={k:?}"))
                        .collect::<Vec<_>>();
                    if !world.enabled(
                        &unit,
                        &Predicate::Any(switches.into_iter().map(Predicate::Atom).collect()),
                    ) {
                        continue;
                    }
                }
                let p=p.ok_or_else(||format!("source of `{extern_name}` required by `{unit}` is absent from the supplied Cargo graph"))?;
                let t = p.library()?.clone();
                let edge = extern_name;
                let dep_host = host || t.is_proc_macro();
                let target_key = (
                    p.data().id.repr.clone(),
                    t.kind.clone(),
                    t.name.clone(),
                    dep_host,
                );
                let mut features = dep.features.clone();
                if dep.uses_default_features && p.data().features.contains_key("default") {
                    features.push("default".into());
                }
                for owner in &units[id].0.fixed {
                    if let Some(fs) = pkg.data().features.get(owner) {
                        for f in fs {
                            if let Some((d, feat)) = f.split_once('/')
                                && d.trim_end_matches('?') == alias
                            {
                                features.push(feat.into())
                            }
                        }
                    }
                }
                edges.push((edge, target_key));
                let directory = p.directory().to_owned();
                pending.push((p, t, dep_host, directory, features));
            }
            units[id].0.available = available;
            units[id].1 = edges;
        }
        let (mut units, edges): (Vec<_>, Vec<_>) = units.into_iter().unzip();
        for (i, edges) in edges.into_iter().enumerate() {
            for (alias, key) in edges {
                units[i].deps.push((alias, seen[&key]));
            }
        }
        std::thread_local! {
            static STDLIB: std::cell::LazyCell<[Vec<File>; 3]> = std::cell::LazyCell::new(|| {
                let preludes = [
                    Edition::Edition2015,
                    Edition::Edition2018,
                    Edition::Edition2021,
                    Edition::Edition2024,
                ]
                .into_iter()
                .map(|e| format!("pub mod rust_{e} {{pub use crate::*;}}"))
                .collect::<String>();
                let mut stdlib = [Vec::new(), Vec::new(), Vec::new()];
                for &(m, edition, text) in mbe::stdlib::SOURCES {
                    let (slot, path, module, text) = match m {
                        "core" => (
                            0,
                            "/core/lib.rs".into(),
                            "",
                            format!(
                                "#![no_core]\nmod macros; pub mod panic; pub mod prelude {{{preludes}}}\n{text}"
                            ),
                        ),
                        "alloc" => (
                            1,
                            "/alloc/lib.rs".into(),
                            "",
                            format!("#![no_std]\nextern crate self as alloc; mod macros;\n{text}"),
                        ),
                        "std" => (
                            2,
                            "/std/lib.rs".into(),
                            "",
                            format!(
                                "extern crate self as std; mod macros; pub mod panic; pub mod thread; pub mod prelude {{{preludes}}}\n{text}"
                            ),
                        ),
                        "std::thread" => (
                            2,
                            "/std/thread.rs".into(),
                            "thread",
                            format!("mod local;\n{text}"),
                        ),
                        _ if m.starts_with("core::") => {
                            let s = &m["core::".len()..];
                            (
                                0,
                                format!("/core/{}.rs", s.replace("::", "/")),
                                s,
                                text.into(),
                            )
                        }
                        _ if m.starts_with("alloc::") => {
                            let s = &m["alloc::".len()..];
                            (
                                1,
                                format!("/alloc/{}.rs", s.replace("::", "/")),
                                s,
                                text.into(),
                            )
                        }
                        _ if m.starts_with("std::") => {
                            let s = &m["std::".len()..];
                            (
                                2,
                                format!("/std/{}.rs", s.replace("::", "/")),
                                s,
                                text.into(),
                            )
                        }
                        _ => continue,
                    };
                    let syntax = crate::fragment::file(&text, edition)
                        .expect("valid embedded stdlib source");
                    stdlib[slot].push(File {
                        path: VfsPath::new_virtual_path(path),
                        module: module.into(),
                        conditions: Vec::new(),
                        text: Some(text.into()),
                        syntax,
                    });
                }
                stdlib
            });
        }
        let base = units.len();
        let (core, alloc, std) = (base, base + 1, base + 2);
        for u in &mut units {
            for (name, idx) in [("core", core), ("alloc", alloc), ("std", std)] {
                if !u.deps.iter().any(|(a, _)| a == name) {
                    u.deps.push((name.into(), idx));
                }
            }
        }
        let [core_files, alloc_files, std_files] = STDLIB.with(|s| (**s).clone());
        for (name, files, deps) in [
            ("core", core_files, Vec::new()),
            ("alloc", alloc_files, vec![("core".into(), core)]),
            (
                "std",
                std_files,
                vec![("core".into(), core), ("alloc".into(), alloc)],
            ),
        ] {
            units.push(Unit {
                files,
                kind: base_db::TargetKind::Lib {
                    is_proc_macro: false,
                },
                root: VfsPath::new_virtual_path(format!("/{name}/lib.rs")),
                edition: Edition::Edition2024,
                world: name.into(),
                available: Vec::new(),
                fixed: Vec::new(),
                deps,
                current: None,
            });
        }
        Ok(units)
    }
}
struct Modules<'a> {
    directory: &'a Path,
    edited: Option<(&'a Path, &'a Source)>,
    session: &'a Session,
    edition: Edition,
    files: Vec<File>,
    stack: Vec<PathBuf>,
    canonical: BTreeMap<PathBuf, PathBuf>,
}

impl<'a> Modules<'a> {
    fn load(
        directory: &'a Path,
        root: &Path,
        edition: Edition,
        edited: Option<(&'a Path, &'a Source)>,
        session: &'a Session,
    ) -> Result<Vec<File>> {
        let mut modules = Self {
            directory,
            edition,
            edited,
            session,
            files: Vec::new(),
            stack: Vec::new(),
            canonical: BTreeMap::new(),
        };
        modules.read(root, root.parent().unwrap(), "", &[])?;
        Ok(modules.files)
    }
    fn read(
        &mut self,
        file: &Path,
        modules: &Path,
        name: &str,
        conditions: &[Predicate],
    ) -> Result<()> {
        let path = self.directory.join(file);
        let abs = match self.canonical.get(&path) {
            Some(p) => p.clone(),
            None => {
                let abs = fs::canonicalize(&path)?;
                self.canonical.insert(path.clone(), abs.clone());
                abs
            }
        };
        if self.stack.contains(&abs) {
            return Ok(());
        }
        let (text, root) = match self.edited {
            Some((current, s)) if current == abs => (None, s.root.clone()),
            _ => {
                let raw = fs::read_to_string(&path)?;
                let (rc, node) = self.session.parse(&abs, self.edition, raw);
                (Some(rc), node)
            }
        };
        self.stack.push(abs);
        self.files.push(File {
            path: AbsPathBuf::assert_utf8(path).into(),
            module: name.into(),
            conditions: conditions.to_vec(),
            text,
            syntax: root.clone(),
        });
        self.children(
            &root,
            modules,
            file.parent().unwrap(),
            file,
            name,
            conditions,
        )?;
        self.stack.pop();
        Ok(())
    }

    fn children(
        &mut self,
        root: &SyntaxNode,
        normal: &Path,
        explicit: &Path,
        file: &Path,
        parent: &str,
        under: &[Predicate],
    ) -> Result<()> {
        let local = |node: &SyntaxNode| {
            !node
                .ancestors()
                .skip(1)
                .take_while(|n| n != root)
                .any(|n| ast::Module::can_cast(n.kind()))
        };
        let conditions = |node: &SyntaxNode| {
            under
                .iter()
                .cloned()
                .chain(
                    node.ancestors()
                        .take_while(|n| n != root)
                        .chain([root.clone()])
                        .flat_map(|n| n.children().filter_map(ast::Attr::cast))
                        .filter_map(|a| Predicate::meta(a.meta()?, &mut |s| s)),
                )
                .collect::<Vec<_>>()
        };
        let mut calls = Vec::new();
        let mut mods = Vec::new();
        for node in root.descendants() {
            match node.kind() {
                ra_ap_syntax::SyntaxKind::MACRO_CALL if local(&node) => {
                    if let Some(call) = ast::MacroCall::cast(node) {
                        calls.push(call);
                    }
                }
                ra_ap_syntax::SyntaxKind::MODULE if local(&node) => {
                    if let Some(m) = ast::Module::cast(node) {
                        mods.push(m);
                    }
                }
                _ => {}
            }
        }
        for call in calls {
            let Some(path) = call.path() else { continue };
            if !matches!(
                crate::resolve::path_name(&path).as_str(),
                "include" | "core::include" | "std::include"
            ) {
                continue;
            }
            if let Some(tree) = call.token_tree() {
                let mut tokens = tree
                    .syntax()
                    .children_with_tokens()
                    .filter(|e| !e.kind().is_trivia())
                    .skip(1);
                if let Some(s) = tokens
                    .next()
                    .and_then(|e| e.into_token())
                    .and_then(<ast::String as ast::AstToken>::cast)
                    && tokens.all(|e| {
                        matches!(
                            e.kind(),
                            ra_ap_syntax::T![,]
                                | ra_ap_syntax::T![')']
                                | ra_ap_syntax::T![']']
                                | ra_ap_syntax::T!['}']
                        )
                    })
                    && let Ok(s) = s.value()
                {
                    let included = file.parent().unwrap().join(s.as_ref());
                    if self.directory.join(&included).is_file() {
                        self.read(&included, normal, parent, &conditions(call.syntax()))?;
                    }
                }
            }
        }
        for m in mods {
            let Some(n) = m.name() else { continue };
            let stem = crate::resolve::ident(n.text());
            let logical = if parent.is_empty() {
                stem.into()
            } else {
                format!("{parent}::{stem}")
            };
            let conditions = conditions(m.syntax());
            let mut paths = Vec::new();
            for meta in m.attrs().filter_map(|a| a.meta()) {
                module_paths(meta, &[], &mut paths);
            }
            let default = Predicate::Not(Box::new(Predicate::Any(
                paths.iter().map(|(g, _)| g.clone()).collect(),
            )));
            let base = normal.join(stem);
            for (guard, path) in paths.into_iter().chain([(default, None)]) {
                let mut guards = conditions.clone();
                guards.push(guard);
                let path = path.map(|p| explicit.join(p));
                if let Some(items) = m.item_list() {
                    let base = path.as_deref().unwrap_or(&base);
                    self.children(items.syntax(), base, base, file, &logical, &guards)?;
                } else if let Some(p) = path {
                    if self.directory.join(&p).is_file() {
                        self.read(&p, p.parent().unwrap(), &logical, &guards)?;
                    }
                } else {
                    for p in [normal.join(format!("{stem}.rs")), base.join("mod.rs")] {
                        if self.directory.join(&p).is_file() {
                            self.read(&p, &base, &logical, &guards)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn module_paths(meta: ast::Meta, under: &[Predicate], out: &mut Vec<(Predicate, Option<PathBuf>)>) {
    match meta {
        ast::Meta::CfgAttrMeta(a) => {
            if let Some(p) = a.cfg_predicate() {
                let mut conditions = under.to_vec();
                conditions.push(Predicate::syntax(p, &mut |s| s));
                for m in a.metas() {
                    module_paths(m, &conditions, out)
                }
            }
        }
        ast::Meta::KeyValueMeta(m) if m.path().is_some_and(|p| p.to_string() == "path") => {
            if let Some(ast::Expr::Literal(l)) = m.expr()
                && let ast::LiteralKind::String(s) = l.kind()
                && let Ok(v) = s.value()
            {
                out.push((
                    Predicate::All(under.to_vec()),
                    Some(PathBuf::from(v.as_ref())),
                ));
            }
        }
        _ => {}
    }
}
