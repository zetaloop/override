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
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fmt, fs,
    path::{Path, PathBuf},
    rc::Rc,
};

use crate::sources::Input;

pub(crate) type Parsed = RefCell<HashMap<(PathBuf, Edition), (Rc<str>, SyntaxNode)>>;

#[derive(Debug, Default)]
struct Snapshot {
    paths: BTreeMap<PathBuf, PathBuf>,
    texts: HashMap<PathBuf, Rc<str>>,
    libraries: HashMap<(PathBuf, Edition), Rc<[File]>>,
}

#[derive(Debug)]
pub(crate) struct Site {
    pub target: Target,
    pub edition: Edition,
    pub module: String,
    pub conditions: Predicate,
    file: VfsPath,
    pub(crate) files: Rc<[File]>,
    snapshot: Rc<RefCell<Snapshot>>,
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
        let snapshot = Rc::new(RefCell::new(Snapshot::default()));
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
            let files = Modules::load(
                &self.directory,
                root,
                edition,
                Some((&edited, source)),
                &self.parsed,
                &mut snapshot.borrow_mut(),
            )?;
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
                    snapshot: snapshot.clone(),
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
                    let mut files = site.files.clone();
                    for (i, original) in site.files.iter().enumerate() {
                        if original.path == site.file && original.syntax != src.root {
                            let file = &mut Rc::make_mut(&mut files)[i];
                            file.syntax = src.root.clone();
                            file.text = None;
                        }
                    }
                    files
                } else {
                    let mut snapshot = site.snapshot.borrow_mut();
                    let key = (dir.join(root), edition);
                    if let Some(files) = snapshot.libraries.get(&key) {
                        files.clone()
                    } else {
                        let files =
                            Modules::load(&dir, root, edition, None, &self.parsed, &mut snapshot)?;
                        snapshot.libraries.insert(key, files.clone());
                        files
                    }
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
                let p = p.ok_or_else(|| {
                    format!("source of `{extern_name}` required by `{unit}` is absent from the supplied Cargo graph")
                })?;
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
                let directory = self
                    .members
                    .get(&p.index)
                    .cloned()
                    .unwrap_or_else(|| p.directory().to_owned());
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
        Ok(units)
    }
}
struct Modules<'a> {
    directory: &'a Path,
    edited: Option<(&'a Path, &'a Source)>,
    parsed: &'a Parsed,
    edition: Edition,
    files: Vec<File>,
    stack: Vec<PathBuf>,
    snapshot: &'a mut Snapshot,
}

impl<'a> Modules<'a> {
    fn load(
        directory: &'a Path,
        root: &Path,
        edition: Edition,
        edited: Option<(&'a Path, &'a Source)>,
        parsed: &'a Parsed,
        snapshot: &'a mut Snapshot,
    ) -> Result<Rc<[File]>> {
        let mut modules = Self {
            directory,
            edition,
            edited,
            parsed,
            files: Vec::new(),
            stack: Vec::new(),
            snapshot,
        };
        modules.read(root, root.parent().unwrap(), "", &[])?;
        Ok(modules.files.into())
    }
    fn read(
        &mut self,
        file: &Path,
        modules: &Path,
        name: &str,
        conditions: &[Predicate],
    ) -> Result<()> {
        let path = self.directory.join(file);
        let abs = match self.snapshot.paths.get(&path) {
            Some(p) => p.clone(),
            None => {
                let abs = fs::canonicalize(&path)?;
                self.snapshot.paths.insert(path.clone(), abs.clone());
                abs
            }
        };
        if self.stack.contains(&abs) {
            return Ok(());
        }
        let (text, root) = match self.edited {
            Some((current, s)) if current == abs => (None, s.root.clone()),
            _ => {
                let raw = match self.snapshot.texts.entry(abs.clone()) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        e.insert(fs::read_to_string(&path)?.into())
                    }
                };
                let mut parsed = self.parsed.borrow_mut();
                let key = (abs.clone(), self.edition);
                let (text, node) = match parsed.get(&key) {
                    Some((text, node)) if text == raw => (text.clone(), node.clone()),
                    _ => {
                        let node = ra_ap_syntax::SourceFile::parse(raw, self.edition).syntax_node();
                        let text = raw.clone();
                        parsed.insert(key, (text.clone(), node.clone()));
                        (text, node)
                    }
                };
                (Some(text), node)
            }
        };
        self.stack.push(abs);
        self.files.push(File {
            path: AbsPathBuf::assert_utf8(path).into(),
            module: name.into(),
            conditions: conditions.to_vec(),
            text,
            syntax: root.clone(),
            positions: Default::default(),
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
        let case = Case::default();
        let conditions = |node: &SyntaxNode| {
            under
                .iter()
                .cloned()
                .chain(
                    node.ancestors()
                        .take_while(|n| n != root)
                        .chain([root.clone()])
                        .flat_map(|n| case.predicates("", &n)),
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
