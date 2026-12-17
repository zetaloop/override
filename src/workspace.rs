use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    rc::Rc,
};

use cargo_metadata::{DependencyKind, semver::Version};
use toml::Value;

use crate::{Manifest, Package, PackageDir, Result, output::owned, sources::manifest};

pub struct Workspace {
    members: Vec<(String, Package)>,
    version: Version,
}

impl Workspace {
    /// Derive the products and the packages connecting them to the edited dependencies.
    pub fn derive(
        products: &[Package],
        edited: &[Package],
        version: &str,
        name: impl Fn(&Package) -> String,
    ) -> Result<Self> {
        let root = Package::for_products(products)?;
        let graph = root
            .graph
            .resolve
            .as_ref()
            .ok_or("missing Cargo dependency graph")?;
        let nodes: BTreeMap<_, _> = graph.nodes.iter().map(|n| (&n.id, n)).collect();
        let mut selected: BTreeSet<_> = products
            .iter()
            .chain(edited)
            .map(|p| &p.data().id)
            .collect();
        let mut seen = BTreeSet::new();
        let mut order = Vec::new();
        let mut pending: Vec<_> = products.iter().map(|p| (&p.data().id, false)).collect();
        while let Some((id, visited)) = pending.pop() {
            let node = nodes
                .get(id)
                .ok_or_else(|| format!("missing package `{id}` in Cargo graph"))?;
            let deps = node.deps.iter().filter(|d| {
                d.dep_kinds
                    .iter()
                    .any(|k| k.kind != DependencyKind::Development)
            });
            if visited {
                if selected.contains(id) || deps.into_iter().any(|d| selected.contains(&d.pkg)) {
                    selected.insert(id);
                    order.push(id);
                }
            } else if seen.insert(id) {
                pending.push((id, true));
                pending.extend(deps.map(|d| (&d.pkg, false)));
            }
        }
        if let Some(missing) = selected.difference(&seen).next() {
            return Err(format!("no product depends on `{missing}`").into());
        }
        let mut members = Vec::new();
        let mut names = BTreeSet::new();
        for id in order {
            let index = root
                .graph
                .packages
                .iter()
                .position(|p| &p.id == id)
                .ok_or_else(|| format!("missing Cargo package `{id}`"))?;
            let package = Package {
                index,
                ..root.clone()
            };
            let name = name(&package);
            if Path::new(&name).file_name() != Some(name.as_ref()) {
                return Err(format!("invalid package directory `{name}`").into());
            }
            if !names.insert(name.clone()) {
                return Err(format!("multiple packages named `{name}`").into());
            }
            members.push((name, package));
        }
        Ok(Self {
            members,
            version: version.parse()?,
        })
    }

    pub fn members(&self) -> impl Iterator<Item = (&str, &Package)> {
        self.members.iter().map(|(name, p)| (name.as_str(), p))
    }

    /// A dependency entry for a generated member, including its local path.
    pub fn dependency(&self, package: &Package) -> Option<Manifest> {
        let (name, _) = self
            .members()
            .find(|(_, p)| p.data().id == package.data().id)?;
        let mut dep = Manifest::new();
        dep.insert("package".into(), name.into());
        dep.insert("version".into(), format!("={}", self.version).into());
        dep.insert("path".into(), format!("../{name}").into());
        Some(dep)
    }

    pub fn patch(
        &self,
        output: impl AsRef<Path>,
        mut edit: impl FnMut(&str, &mut PackageDir) -> Result<()>,
    ) -> Result<()> {
        let output = output.as_ref();
        fs::create_dir_all(output)?;
        let path = output.join("Cargo.toml");
        let mut previous = None;
        let mut retired = Vec::new();
        if path.try_exists()? {
            let text = fs::read_to_string(&path)?;
            let old: Manifest = toml::from_str(&text)?;
            let members = old
                .get("workspace")
                .and_then(|w| w.get("members"))
                .and_then(Value::as_array)
                .filter(|_| !old.contains_key("package"))
                .ok_or("expected a generated workspace")?;
            for member in members {
                let name = member.as_str().ok_or("invalid workspace member")?;
                if Path::new(name).file_name() != Some(name.as_ref()) {
                    return Err(format!("invalid workspace member `{name}`").into());
                }
                let dir = output.join(name);
                if dir.try_exists()? {
                    if !owned(&dir) {
                        return Err(format!(
                            "{} is not a prepared source directory",
                            dir.display()
                        )
                        .into());
                    }
                    if !self.members().any(|(n, _)| n == name) {
                        retired.push(dir);
                    }
                }
            }
            previous = Some(text);
        }
        let stage = tempfile::tempdir_in(output)?;
        let mut prepared = Vec::new();
        let mut directories = BTreeMap::new();
        for (name, package) in self.members() {
            let mut dir = package.prepare(&stage.path().join(name))?;
            dir.manifest(|manifest| {
                let info = manifest["package"]
                    .as_table_mut()
                    .ok_or("invalid package table")?;
                info.remove("resolver");
                info.insert("name".into(), name.into());
                info.insert("version".into(), self.version.to_string().into());
                let mut renamed = BTreeMap::new();
                manifest::dependencies(package, manifest, |alias, dep, entry| {
                    if let Some(other) = package.resolved_dependency(dep)?
                        && let Some(replacement) = self.dependency(&other)
                    {
                        // Adding `package` makes Cargo use the dependency key as the extern name.
                        if dep.rename.is_none() {
                            let library = &other.library()?.name;
                            if alias.replace('-', "_") != *library {
                                renamed.insert(alias.clone(), library.clone());
                                alias.clone_from(library);
                            }
                        }
                        let mut detail = entry.as_table().cloned().unwrap_or_default();
                        for source in ["registry", "registry-index", "git", "tag", "branch", "rev"]
                        {
                            detail.remove(source);
                        }
                        detail.extend(replacement);
                        *entry = Value::Table(detail);
                    }
                    Ok(())
                })?;
                if !renamed.is_empty() && !package.data().features.is_empty() {
                    let mut features = package.data().features.clone();
                    for feature in features.values_mut().flatten() {
                        if let Some(dep) = feature.strip_prefix("dep:")
                            && let Some(name) = renamed.get(dep)
                        {
                            *feature = format!("dep:{name}");
                        } else if let Some((dep, _)) = feature.split_once('/') {
                            let dep = dep.trim_end_matches('?');
                            if let Some(name) = renamed.get(dep) {
                                feature.replace_range(..dep.len(), name);
                            }
                        }
                    }
                    manifest.insert("features".into(), Value::try_from(features)?);
                }
                Ok(())
            })?;
            directories.insert(package.index, dir.directory().to_owned());
            prepared.push((name, dir));
        }
        let directories = Rc::new(directories);
        for (name, mut dir) in prepared {
            dir.members = directories.clone();
            edit(name, &mut dir)?;
        }
        let members: Vec<_> = self.members().map(|(name, _)| name).collect();
        let workspace = toml::toml! {
            [workspace]
            members = (members)
            resolver = "3"
        };
        let text = toml::to_string(&workspace)?;
        for (name, package) in self.members() {
            package.install(&stage.path().join(name), &output.join(name))?;
        }
        if previous.as_ref() != Some(&text) {
            fs::write(path, text)?;
        }
        for dir in retired {
            fs::rename(&dir, stage.path().join(dir.file_name().unwrap()))?;
        }
        Ok(())
    }
}
