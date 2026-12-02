use std::{
    collections::BTreeSet,
    env,
    fmt::Write,
    fs,
    path::{Path, PathBuf},
    process::Command,
};

use ra_ap_syntax::{
    AstNode, Edition, SourceFile, SyntaxKind, SyntaxNode, TextRange, WalkEvent, ast,
    ast::{AstToken, HasAttrs, HasModuleItem},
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
    macros(&library, &out)?;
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

fn macros(library: &Path, out: &Path) -> Result<()> {
    let mut output = String::from("pub const SOURCES: &[(&str, span::Edition, &str)] = &[\n");
    for (krate, files) in [
        ("core", &["lib.rs", "macros/mod.rs", "panic.rs"][..]),
        ("alloc", &["lib.rs", "macros.rs"][..]),
        (
            "std",
            &[
                "lib.rs",
                "macros.rs",
                "panic.rs",
                "thread/mod.rs",
                "thread/local.rs",
            ][..],
        ),
    ] {
        let directory = library.join(krate);
        let edition = edition(&directory)?;
        for file in files {
            let name = file.trim_end_matches(".rs").trim_end_matches("/mod");
            let module = if name == "lib" {
                krate.to_owned()
            } else {
                format!("{krate}::{}", name.replace('/', "::"))
            };
            let path = directory.join("src").join(file);
            let input = fs::read_to_string(&path)
                .map_err(|error| format!("{}: {error}", path.display()))?;
            let parsed = SourceFile::parse(&input, edition);
            let source = declarations(parsed.tree().items())?;
            writeln!(
                output,
                "    ({module:?}, span::Edition::{edition:?}, {source:?}),"
            )?;
        }
    }
    output.push_str("];\n");
    Ok(fs::write(out.join("stdlib.rs"), output)?)
}

fn interfaces(library: &Path, out: &Path) -> Result<()> {
    let mut catalog = String::from(
        "type Files<'a> = &'a [(&'a str, &'a str)];\npub const CRATES: &[(&str, crate::Edition, Files<'_>)] = &[\n",
    );
    for name in ["core", "alloc", "std"] {
        let directory = library.join(name);
        let edition = edition(&directory)?;
        writeln!(catalog, "    ({name:?}, crate::Edition::{edition:?}, &[")?;
        let mut directories = BTreeSet::from([directory.join("src")]);
        let mut seen = BTreeSet::new();
        let mut paths = BTreeSet::new();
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
                for attr in root.descendants().filter_map(ast::KeyValueMeta::cast) {
                    if attr.path().is_some_and(|p| p.syntax().text() == "path")
                        && let Some(ast::Expr::Literal(literal)) = attr.expr()
                        && let Some(value) = ast::String::cast(literal.token())
                        && let Ok(value) = value.value()
                        && let Ok(target) = fs::canonicalize(path.with_file_name(value.as_ref()))
                        && target.starts_with(library)
                        && !target.starts_with(&directory)
                        && let Some(parent) = target.parent()
                    {
                        directories.insert(parent.to_owned());
                    }
                }
                let relative = path.strip_prefix(library)?;
                let target = out.join("sysroot").join(relative);
                fs::create_dir_all(target.parent().ok_or("missing interface directory")?)?;
                fs::write(target, interface(root))?;
                paths.insert(relative.to_string_lossy().replace('\\', "/"));
            }
        }
        for path in paths {
            writeln!(
                catalog,
                "        ({path:?}, include_str!(\"sysroot/{path}\")),"
            )?;
        }
        catalog.push_str("    ]),\n");
    }
    catalog.push_str("];\n");
    Ok(fs::write(out.join("sysroot.rs"), catalog)?)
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
                || ast::Attr::cast(n.clone())
                    .is_some_and(|attr| attr.simple_name().as_deref() == Some("doc"))
                || (ast::Item::can_cast(n.kind()) || SourceFile::can_cast(n.kind()))
                    && n.children().filter_map(ast::Attr::cast).any(|a| {
                        matches!(a.meta(), Some(ast::Meta::CfgMeta(c)) if c.cfg_predicate().is_some_and(|p|p.syntax().text()=="test"))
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

fn declarations(items: impl Iterator<Item = ast::Item>) -> Result<String> {
    let mut source = String::new();
    for item in items {
        let node = item.syntax();
        let text = match &item {
            ast::Item::Use(import)
                if import
                    .attrs()
                    .any(|attr| attr.simple_name().as_deref() == Some("prelude_import")) =>
            {
                continue;
            }
            ast::Item::MacroRules(_)
            | ast::Item::MacroDef(_)
            | ast::Item::Use(_)
            | ast::Item::ExternCrate(_) => header(node, node.text_range().end())?,
            ast::Item::Module(module) => {
                let Some(list) = module.item_list() else {
                    continue;
                };
                let contents = declarations(list.items())?;
                if contents.is_empty() {
                    continue;
                }
                format!(
                    "{}{{\n{contents}}}",
                    header(node, list.syntax().text_range().start())?
                )
            }
            _ => continue,
        };
        for attr in item.attrs().filter(|attr| {
            matches!(
                attr.simple_name().as_deref(),
                Some(
                    "cfg"
                        | "cfg_attr"
                        | "macro_export"
                        | "macro_use"
                        | "rustc_builtin_macro"
                        | "rustc_macro_transparency"
                )
            )
        }) {
            writeln!(source, "{attr}")?;
        }
        writeln!(source, "{text}")?;
    }
    Ok(source)
}

fn header(node: &SyntaxNode, end: ra_ap_syntax::TextSize) -> Result<String> {
    let start = node
        .children_with_tokens()
        .find(|element| {
            !element.kind().is_trivia()
                && !matches!(element.kind(), SyntaxKind::ATTR | SyntaxKind::DOC_COMMENT)
        })
        .ok_or("standard library declaration has no header")?
        .text_range()
        .start();
    Ok(node
        .text()
        .slice(TextRange::new(start, end) - node.text_range().start())
        .to_string())
}
