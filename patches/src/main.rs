use std::{env, fs, path::Path};

use r#override::{Manifest, Package, Result, Sources, root};
use toml::Value;

mod data;

fn main() -> Result<()> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/out");
    let patches = Package::load(env!("CARGO_MANIFEST_PATH"))?;
    let version = env!("CARGO_PKG_VERSION");
    let syntax = patches.dependency("ra_ap_syntax")?;
    let hir = patches.dependency("hir")?;
    let ide = hir.dependency("hir-ide")?;
    let ty = ide.dependency("hir-ty")?;
    let defs = ty.dependency("hir-def")?;
    let expand = defs.dependency("hir-expand")?;
    let mbe = expand.dependency("mbe")?;
    let packages = [
        ("override-lexer", syntax.dependency("ra-ap-rustc_lexer")?),
        (
            "override-format",
            defs.dependency("ra-ap-rustc_parse_format")?,
        ),
        ("override-parser", syntax.dependency("parser")?),
        ("override-syntax", syntax),
        ("override-span", mbe.dependency("span")?),
        ("override-tt", mbe.dependency("tt")?),
        ("override-syntax-bridge", mbe.dependency("syntax-bridge")?),
        ("override-mbe", mbe),
        ("override-cfg", defs.dependency("cfg")?),
        ("override-base-db", defs.dependency("base-db")?),
        ("override-hir-expand", expand),
        ("override-hir-def", defs),
        ("override-hir-ty", ty),
        ("override-hir-ide", ide),
        ("override-hir", hir),
    ];

    for &(name, ref upstream) in &packages {
        let mut sources = prepare(upstream, &out.join(name), name, version)?;
        if name == "override-lexer" {
            embed_unicode(&mut sources, &patches)?;
        }
        if name == "override-mbe" {
            mount(
                &mut sources,
                "stdlib",
                include_str!(concat!(env!("OUT_DIR"), "/stdlib.rs")),
            )?;
        }
        if name == "override-hir" {
            let out = sources.path("src/sysroot")?;
            for &(_, _, files) in r#override::sysroot::CRATES {
                for &(path, text) in files {
                    let file = out.join(path);
                    fs::create_dir_all(file.parent().ok_or("missing interface directory")?)?;
                    fs::write(file, text)?;
                }
            }
            fs::write(
                sources.path("COPYRIGHT-library.html")?,
                include_bytes!(concat!(env!("OUT_DIR"), "/COPYRIGHT-library.html")),
            )?;
            mount(
                &mut sources,
                "sysroot",
                include_str!(concat!(env!("OUT_DIR"), "/sysroot.rs")),
            )?;
        }
        sources.manifest(|manifest| {
            let dependencies = table(manifest, "dependencies")?;
            if matches!(name, "override-lexer" | "override-syntax") {
                dependencies.remove("unicode-ident");
                dependencies.remove("unicode-properties");
            }
            for (alias, entry) in dependencies {
                let package = entry
                    .get("package")
                    .and_then(Value::as_str)
                    .unwrap_or(alias);
                if let Some(&(replacement, _)) = packages
                    .iter()
                    .find(|(_, p)| p.data().name.as_str() == package)
                {
                    let dep = entry
                        .as_table_mut()
                        .ok_or_else(|| format!("invalid dependency `{alias}`"))?;
                    dep.insert("package".into(), replacement.into());
                    dep.insert("version".into(), format!("={version}").into());
                    dep.insert("path".into(), format!("../{replacement}").into());
                }
            }
            if name == "override-syntax" {
                table(manifest, "package")?.remove("metadata");
            }
            Ok(())
        })?;
    }

    let members: Vec<_> = packages.iter().map(|(name, _)| *name).collect();
    let workspace = toml::toml! {
        [workspace]
        members = (members)
        resolver = "3"
    };
    fs::write(out.join("Cargo.toml"), toml::to_string(&workspace)?)?;
    Ok(())
}

fn mount(sources: &mut Sources, name: &str, text: &str) -> Result<()> {
    let file = format!("{name}.rs");
    fs::write(sources.path("src")?.join(&file), text)?;
    sources.edit("src/lib.rs", |source| {
        source
            .select(root())?
            .mount_module(&format!("pub mod {name}"), file)
    })
}

fn embed_unicode(sources: &mut Sources, patches: &Package) -> Result<()> {
    sources.edit("src/lib.rs", |source| {
        source.select(root())?.add_use(
            "use crate::unicode::{ident as unicode_ident, properties as unicode_properties};",
        )?;
        source
            .select(root())?
            .mount_module("mod unicode", "unicode.rs")
    })?;
    fs::write(sources.path("src/unicode.rs")?, include_str!("unicode.rs"))?;
    fs::write(sources.path("src/unicode_data.rs")?, data::generate()?)?;
    fs::copy(
        patches
            .dependency("unicode-ident")?
            .directory()
            .join("LICENSE-UNICODE"),
        sources.path("LICENSE-UNICODE")?,
    )?;
    Ok(())
}

fn prepare(upstream: &Package, out: &Path, name: &str, version: &str) -> Result<Sources> {
    let mut sources = upstream.prepare(out)?;
    for file in ["Cargo.toml.orig", ".cargo_vcs_info.json", "Cargo.lock"] {
        let path = sources.path(file)?;
        if path.try_exists()? {
            fs::remove_file(path)?;
        }
    }
    let mit = format!(
        "Copyright (c) The Rust Project Contributors\nCopyright (c) 2026 zetaloop\n\n{}",
        include_str!("../../LICENSE")
            .split_once("Permission")
            .map(|(_, notice)| format!("Permission{notice}"))
            .ok_or("LICENSE has no permission notice")?
    );
    if name == "override-hir" {
        fs::write(
            sources.path("LICENSE")?,
            format!(
                "The standard library interfaces in src/sysroot are covered by the notices and license texts in COPYRIGHT-library.html. Other sources:\n\n{mit}"
            ),
        )?;
    } else {
        fs::write(sources.path("LICENSE-MIT")?, mit)?;
    }
    let data = upstream.data();
    sources.manifest(|manifest| {
        let package = table(manifest, "package")?;
        package.insert("name".into(), name.into());
        package.insert("version".into(), version.into());
        if name == "override-hir" {
            package.remove("license");
            package.insert("license-file".into(), "LICENSE".into());
        } else {
            let license = if name == "override-lexer" {
                "MIT AND Unicode-3.0"
            } else {
                "MIT"
            };
            package.insert("license".into(), license.into());
        }
        package.insert(
            "description".into(),
            format!("{} {} for override", data.name, data.version).into(),
        );
        package.insert(
            "repository".into(),
            "https://github.com/zetaloop/override".into(),
        );
        package.insert(
            "exclude".into(),
            Value::Array(vec![".override-source".into()]),
        );
        Ok(())
    })?;
    Ok(sources)
}

fn table<'a>(manifest: &'a mut Manifest, name: &str) -> Result<&'a mut Manifest> {
    manifest
        .get_mut(name)
        .and_then(Value::as_table_mut)
        .ok_or_else(|| format!("manifest has no {name} table").into())
}
