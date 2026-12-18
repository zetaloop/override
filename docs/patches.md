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
override = "0.8"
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
    upstream.patch(out, |sources| {
        sources.edit("src/lib.rs", |source| {
            source.select(item("Either"))?.add_attribute("#[must_use]")
        })?;
        sources.manifest(|manifest| {
            let package = manifest["package"].as_table_mut().unwrap();
            package.insert("name".into(), "checked-either".into());
            package.insert("version".into(), "0.1.0".into());
            package.insert("exclude".into(), vec![".override-source"].into());
            Ok(())
        })
    })
}
```

`patch` gives the closure a `PackageDir` populated from the registry archive, vendored file list, or Cargo package file list. When the closure succeeds, the output directory mirrors the edited tree. Unchanged files keep their identity and modification time. Keep build products outside that directory.

### Supplying your own sources

`r#override::sync(staged, output)` mirrors a disposable source tree into an empty or previously generated directory on the same filesystem. For a workspace that shares its output directory with other tools, pass the directories you generate in full to `sync_workspace`. Both functions are available with default features disabled.

```rust
r#override::sync_workspace(staged, output, ["engine", "crates/adapter"])?;
```

Here `engine/` and `crates/adapter/` mirror the staged trees exactly. Other staged files, such as `Cargo.lock` and `.cargo/config.toml`, are managed individually. The `.override-source` file at the workspace root records these paths so a later run can remove a retired package or configuration file while leaving unrelated files such as `.cargo/local.toml` alone.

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

Suppose `engine` depends on `adapter`, which depends on `either`. To ship `engine` with the edited `either`, supply the product and the dependencies you plan to edit:

```rust
let adapter = engine.dependency("adapter")?;
let either = adapter.dependency("either")?;
let workspace = r#override::Workspace::derive(&[engine], &[either], "0.1.0", |p| {
    format!("checked-{}", p.data().name)
})?;
workspace.patch(out, |workspace| {
    for (name, sources) in workspace.members() {
        if name == "checked-either" {
            sources.edit("src/lib.rs", |source| {
                source.select(item("Either"))?.add_attribute("#[must_use]")
            })?;
        }
    }
    workspace.manifest(|manifest| {
        let profile: r#override::Manifest = "[dev]\ndebug = 1".parse()?;
        manifest.insert("profile".into(), profile.into());
        Ok(())
    })
})?;
```

`Workspace::derive` follows normal and build dependencies from the products in one Cargo graph. It includes `adapter` automatically. Declare the products as direct dependencies of the patch workspace so Cargo can resolve all their features, including optional paths to the edited crates. When using `Package::from_metadata`, supply a graph covering the features you ship.

`patch` gives the closure a `WorkspaceDir` containing the root manifest and all member packages. `members()` yields dependencies before their users. Edits to a dependency are visible when editing the packages that use it. Give each member a distinct package name, including when multiple versions of an upstream package occur in the graph.

`manifest` writes the root `Cargo.toml` immediately. To resolve a lockfile, copy the starting lockfile to `workspace.path("Cargo.lock")?` and run `cargo update --workspace` in `workspace.directory()` inside the closure. Return an error if the command fails. Only a successful closure updates the output, using the same [workspace synchronization](#supplying-your-own-sources) as `sync_workspace`.

Dependencies within the group use local paths and exact versions. Rust imports, feature names and platform conditions stay in place. Include a test-only crate among the products to generate it too. For an additional dependency introduced by the patch, `workspace.dependency(&package)` on the derived `Workspace` gives the corresponding manifest table.

Run `cargo publish --workspace` from the generated workspace. See [patches/src/main.rs](../patches/src/main.rs) for a multi-crate setup.

## Using an existing metadata graph

When you already have a `cargo_metadata::Metadata` value, select a package by ID with `Package::from_metadata` and attach Cargo's registry configuration via `Config`:

```rust
use r#override::{Config, Package};

let config = Config::load_with_cwd(project)?;
let package = Package::from_metadata(metadata, &id)?.config(config);
package.patch(destination, |sources| {
    sources.edit("src/lib.rs", |source| {
        source.select(r#override::item("State"))?.set_visibility("pub")
    })
})?;
```

Apply any `--config` overrides from the original Cargo invocation to `config` as well. When a dependency name resolves to different packages across target platforms, pass the matching entry from `package.data().dependencies` to `package.resolve(declaration)?`.
