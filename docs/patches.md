# Patch workspaces

A patch workspace keeps your edits to an upstream dependency in a small Rust program that generates an updated crate ready to depend on or publish.

## Declare the upstream packages

Suppose your project uses `either` and you want `#[must_use]` on `Either`. Create a dedicated workspace in `patches/Cargo.toml` pinning the upstream crate:

```toml
[package]
name = "patches"
edition = "2024"
publish = false

[workspace]
exclude = ["target/out"]

[dependencies]
override = "0.7"
either = "=1.19.0"
```

## Prepare, edit and write

In `patches/src/main.rs`, add `#[must_use]` to `Either` and rename the package to `checked-either`:

```rust
use std::path::Path;
use r#override::{Package, Result, item};

fn main() -> Result<()> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/out/checked-either");
    let upstream = Package::load(env!("CARGO_MANIFEST_PATH"))?.dependency("either")?;
    let mut sources = upstream.prepare(out)?;
    sources.edit("src/lib.rs", |source| {
        source.select(item("Either"))?.add_attribute("#[must_use]")
    })?;
    sources.manifest(|manifest| {
        let package = manifest["package"].as_table_mut().unwrap();
        package.insert("name".into(), "checked-either".into());
        package.insert("version".into(), "0.1.0".into());
        let generated = vec![".override-source", "Cargo.toml.orig", ".cargo_vcs_info.json"];
        package.insert("exclude".into(), generated.into());
        Ok(())
    })?;
    Ok(())
}
```

`prepare` populates the output directory from the registry archive, vendored file list, or Cargo package file list, recreating a clean copy on each run.

## Trying the edited crate

Run `cargo run --manifest-path patches/Cargo.toml`, then point your project's `either` dependency at the generated crate:

```toml
[dependencies]
either = { package = "checked-either", path = "patches/target/out/checked-either" }
```

Existing code continues to import `either::Either`, and discarding an `Either` value now triggers a compiler warning. To publish, run `cargo publish --manifest-path patches/target/out/checked-either/Cargo.toml` and switch `path` to `version = "0.1.0"`.

## Editing across files

Paths passed to `edit` and `read` are relative to the prepared directory. Each file is analyzed within its Cargo target, which supplies its module path and dependencies. To analyze files in another target such as a build script, call `sources.target(upstream.build_script()?)?` first.

Code that only appears during a build, such as a file the build script writes to `OUT_DIR`, can be attached to its module:

```rust
let generated = Source::parse("pub struct Id(pub u32);", upstream.edition()?)?;
sources.edit("src/worker.rs", |source| {
    source.add_source("schema", &generated);
    source.select(item("Worker::run").if_expr())?
        .control_flow().extract("fn check(id: crate::schema::Id)", &["id"])
})?;
```

`edit` writes the file when the closure succeeds, and `sources.path("config.txt")?` returns the path to any other file in the prepared copy. See [Editing Rust](editing.md) for the editing API.

## Publishing related crates

When another generated crate depends on `either`, rewrite its manifest entry to point at `checked-either` while keeping the `either` dependency key:

```rust
sources.manifest(|manifest| {
    let dependency = manifest["dependencies"]["either"].as_table_mut().unwrap();
    dependency.insert("package".into(), "checked-either".into());
    dependency.insert("version".into(), "=0.1.0".into());
    dependency.insert("path".into(), "../checked-either".into());
    Ok(())
})?;
```

Add a workspace `Cargo.toml` under `target/out` listing the generated crates, then run `cargo publish --workspace` from that directory. See [patches/src/main.rs](../patches/src/main.rs) for a multi-crate setup.

## Using an existing metadata graph

When you already have a `cargo_metadata::Metadata` value, select a package by ID with `Package::from_metadata` and attach Cargo's registry configuration via `Config`:

```rust
use r#override::{Config, Package};

let config = Config::load_with_cwd(project)?;
let package = Package::from_metadata(metadata, &id)?.config(config);
let sources = package.prepare(destination)?;
```

Apply any `--config` overrides from the original Cargo invocation to `config` as well. When a dependency name resolves to different packages across target platforms, pass the matching entry from `package.data().dependencies` to `package.resolve(declaration)?`.
