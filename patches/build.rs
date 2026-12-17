use std::{
    collections::BTreeSet,
    env,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use ra_ap_syntax::{
    AstNode, Edition, SourceFile, SyntaxKind, SyntaxNode, WalkEvent, ast, ast::AstToken,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let rustc = env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let sysroot = Command::new(&rustc).args(["--print", "sysroot"]).output()?;
    if !sysroot.status.success() {
        return Err(String::from_utf8(sysroot.stderr)?.into());
    }
    let sysroot = Path::new(str::from_utf8(&sysroot.stdout)?.trim());
    let library = fs::canonicalize(sysroot.join("lib/rustlib/src/rust/library"))?;
    let copyright = sysroot.join("share/doc/rust/COPYRIGHT-library.html");
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing Cargo output directory")?);
    println!("cargo::rerun-if-changed={}", library.display());
    println!("cargo::rerun-if-changed={}", copyright.display());
    interfaces(&library, &out)?;
    fs::copy(copyright, out.join("COPYRIGHT-library.html"))?;
    Ok(())
}

fn edition(directory: &Path) -> Result<Edition> {
    let manifest = directory.join("Cargo.toml");
    let manifest: toml::Table = toml::from_str(
        &fs::read_to_string(&manifest)
            .map_err(|error| format!("{}: {error}", manifest.display()))?,
    )?;
    Ok(manifest["package"]["edition"]
        .as_str()
        .ok_or("missing standard library edition")?
        .parse()?)
}

fn interfaces(library: &Path, out: &Path) -> Result<()> {
    let mut catalog = String::from(
        "type Files<'a> = &'a [(&'a str, &'a str)];\npub const CRATES: &[(&str, crate::Edition, Files<'_>)] = &[\n",
    );
    let mut macros = String::from("pub const MACROS: &[(&str, crate::Edition, Files<'_>)] = &[\n");
    for (k, name) in ["core", "alloc", "std"].into_iter().enumerate() {
        let directory = library.join(name);
        let edition = edition(&directory)?;
        writeln!(catalog, "    ({name:?}, crate::Edition::{edition:?}, &[")?;
        writeln!(macros, "    (CRATES[{k}].0, CRATES[{k}].1, &[")?;
        let mut directories = BTreeSet::from([directory.join("src")]);
        let mut seen = BTreeSet::new();
        let mut paths = BTreeSet::new();
        let mut lowering = BTreeSet::new();
        while let Some(dir) = directories.pop_first() {
            if !seen.insert(dir.clone()) {
                continue;
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if entry.file_type()?.is_dir() {
                    directories.insert(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let text = fs::read_to_string(&path)?;
                let root = SourceFile::parse(&text, edition).syntax_node();
                let relative = path
                    .strip_prefix(library)?
                    .to_string_lossy()
                    .replace('\\', "/");
                for attr in root.descendants().filter_map(ast::KeyValueMeta::cast) {
                    let Some(key) = attr.path() else { continue };
                    let Some(ast::Expr::Literal(literal)) = attr.expr() else {
                        continue;
                    };
                    let Some(value) = ast::String::cast(literal.token()) else {
                        continue;
                    };
                    let Ok(value) = value.value() else { continue };
                    // HIR skips the operands of `for` and `?` without these lang items.
                    if key.syntax().text() == "lang"
                        && matches!(
                            value.as_ref(),
                            "into_iter"
                                | "next"
                                | "Some"
                                | "None"
                                | "branch"
                                | "Continue"
                                | "Break"
                        )
                    {
                        lowering.insert(relative.clone());
                        let mut file = relative.as_str();
                        while let Some((parent, _)) = file.rsplit_once('/') {
                            lowering.insert(format!("{parent}/mod.rs"));
                            lowering.insert(format!("{parent}.rs"));
                            file = parent;
                        }
                    }
                    if key.syntax().text() == "path"
                        && let Ok(target) = fs::canonicalize(path.with_file_name(value.as_ref()))
                        && target.starts_with(library)
                        && !target.starts_with(&directory)
                        && let Some(parent) = target.parent()
                    {
                        directories.insert(parent.to_owned());
                    }
                }
                let target = out.join("sysroot").join(&relative);
                fs::create_dir_all(target.parent().ok_or("missing interface directory")?)?;
                fs::write(target, interface(root))?;
                paths.insert(relative);
            }
        }
        for (i, path) in paths.into_iter().enumerate() {
            if lowering.contains(&path)
                || path.split_once("/src/").is_some_and(|(_, p)| {
                    matches!(
                        p,
                        "lib.rs"
                            | "macros.rs"
                            | "macros/mod.rs"
                            | "panic.rs"
                            | "thread/mod.rs"
                            | "thread/local.rs"
                            | "prelude/mod.rs"
                            | "prelude/v1.rs"
                    )
                })
            {
                writeln!(macros, "        CRATES[{k}].2[{i}],")?;
            }
            writeln!(
                catalog,
                "        ({path:?}, include_str!(\"sysroot/{path}\")),"
            )?;
        }
        catalog.push_str("    ]),\n");
        macros.push_str("    ]),\n");
    }
    catalog.push_str("];\n");
    macros.push_str("];\n");
    catalog.push_str(&macros);
    Ok(fs::write(out.join("sysroot.rs"), catalog)?)
}

fn requires_test(predicate: ast::CfgPredicate) -> bool {
    match predicate {
        ast::CfgPredicate::CfgAtom(a) => {
            a.eq_token().is_none() && a.ident_token().is_some_and(|name| name.text() == "test")
        }
        ast::CfgPredicate::CfgComposite(c) => match c.keyword().as_ref().map(|k| k.text()) {
            Some("all") => c.cfg_predicates().any(requires_test),
            Some("any") => c.cfg_predicates().all(requires_test),
            _ => false,
        },
    }
}

fn interface(root: SyntaxNode) -> String {
    let mut output = String::new();
    let mut walk = root.preorder_with_tokens();
    while let Some(event) = walk.next() {
        let WalkEvent::Enter(element) = event else {
            continue;
        };
        if let Some(n) = element.as_node() {
            if ast::BlockExpr::can_cast(n.kind())
                && n.parent()
                    .and_then(ast::Fn::cast)
                    .is_some_and(|f| f.const_token().is_none())
            {
                output.push_str("{}");
                walk.skip_subtree();
            } else if n.kind() == SyntaxKind::DOC_COMMENT
                || ast::Attr::cast(n.clone()).is_some_and(|attr| {
                    attr.simple_name().as_deref() == Some("doc")
                        || matches!(
                            attr.meta(),
                            Some(ast::Meta::CfgAttrMeta(m)) if m.cfg_predicate().is_some_and(requires_test)
                        )
                })
                || (ast::Item::can_cast(n.kind()) || SourceFile::can_cast(n.kind()))
                    && n.children().filter_map(ast::Attr::cast).any(|a| {
                        matches!(
                            a.meta(),
                            Some(ast::Meta::CfgMeta(m)) if m.cfg_predicate().is_some_and(requires_test)
                        )
                    })
            {
                walk.skip_subtree();
            } else if ast::TokenTree::can_cast(n.kind()) {
                output.push_str(&n.to_string());
                walk.skip_subtree();
            }
        } else if let Some(t) = element.as_token() {
            if t.kind().is_trivia() || t.kind() == SyntaxKind::DOC_COMMENT {
                if !output.ends_with(' ') {
                    output.push(' ');
                }
            } else {
                output.push_str(t.text());
            }
        }
    }
    output
}
