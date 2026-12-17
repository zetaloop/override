use std::{env, fs, path::Path};

use r#override::{Manifest, Package, PackageDir, Result, Workspace, root};
use toml::Value;

mod data;

fn main() -> Result<()> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/out");
    let patches = Package::load(env!("CARGO_MANIFEST_PATH"))?;
    let version = env!("CARGO_PKG_VERSION");
    let syntax = patches.dependency("ra_ap_syntax")?;
    let hir = patches.dependency("hir")?;
    let lexer = syntax.dependency("ra-ap-rustc_lexer")?;
    let workspace = Workspace::derive(&[hir], &[lexer, syntax], version, |pkg| {
        let name = pkg.data().name.as_str();
        let suffix = match name {
            "ra-ap-rustc_lexer" => "lexer",
            "ra-ap-rustc_parse_format" => "format",
            _ => name.trim_start_matches("ra_ap_"),
        };
        format!("override-{}", suffix.replace('_', "-"))
    })?;
    workspace.patch(out, |name, sources| {
        prepare(sources, name)?;
        if name == "override-lexer" {
            embed_unicode(sources, &patches)?;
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
                sources,
                "sysroot",
                include_str!(concat!(env!("OUT_DIR"), "/sysroot.rs")),
            )?;
        }
        Ok(())
    })
}

fn mount(sources: &mut PackageDir, name: &str, text: &str) -> Result<()> {
    let file = format!("{name}.rs");
    fs::write(sources.path("src")?.join(&file), text)?;
    sources.edit("src/lib.rs", |source| {
        source
            .select(root())?
            .mount_module(&format!("pub mod {name}"), file)
    })
}

fn embed_unicode(sources: &mut PackageDir, patches: &Package) -> Result<()> {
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

fn prepare(sources: &mut PackageDir, name: &str) -> Result<()> {
    let lock = sources.path("Cargo.lock")?;
    if lock.try_exists()? {
        fs::remove_file(lock)?;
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
    let upstream = sources.package().clone();
    let data = upstream.data();
    sources.manifest(|manifest| {
        if matches!(name, "override-lexer" | "override-syntax") {
            let dependencies = table(manifest, "dependencies")?;
            dependencies.remove("unicode-ident");
            dependencies.remove("unicode-properties");
        }
        let package = table(manifest, "package")?;
        if name == "override-syntax" {
            package.remove("metadata");
        }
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
    })
}

fn table<'a>(manifest: &'a mut Manifest, name: &str) -> Result<&'a mut Manifest> {
    manifest
        .get_mut(name)
        .and_then(Value::as_table_mut)
        .ok_or_else(|| format!("manifest has no {name} table").into())
}
