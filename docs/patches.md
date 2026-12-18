# Patch workspaces

A patch workspace is a small Rust project that generates an edited copy of a dependency. You can publish the result as an ordinary crate. Only the maintainer needs to run the patch program.

## Declare the upstream packages

Suppose you want the compiler to warn when someone discards an `Either` value. Create a separate workspace for the patch in `patches/Cargo.toml`.

```toml
[package]
name = "patches"
edition = "2024"
publish = false

[workspace]
exclude = ["target/out"]

[dependencies]
override = "0.8"

[target.'cfg(any())'.dependencies]
either = "=1.19.0"
```

The `cfg(any())` condition never matches a build target. Cargo includes `either` in the dependency graph that override reads, but skips compiling it for the patch program. This lets you patch a crate that doesn't yet build on your platform.

## Prepare, edit and write

In `patches/src/main.rs`, add `#[must_use]` to the enum and give the edited crate its own package name.

```rust
use std::path::Path;
use r#override::{Package, Result, Source, item};

fn mark_either(source: &mut Source) -> Result<()> {
    source.select(item("Either"))?.add_attribute("#[must_use]")
}

fn main() -> Result<()> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/out/checked-either");
    let upstream = Package::load(env!("CARGO_MANIFEST_PATH"))?.dependency("either")?;
    upstream.patch(out, |sources| {
        sources.edit("src/lib.rs", mark_either)?;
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

Each run starts from a fresh copy of the upstream package. `patch` updates the output only when the closure succeeds. Unchanged files keep their timestamps, so Cargo can reuse previous builds.

## Trying the edited crate

Run `cargo run --manifest-path patches/Cargo.toml`. In your application's `Cargo.toml`, keep the dependency name `either` so that existing imports such as `use either::Either` still work.

```toml
[dependencies]
either = { package = "checked-either", path = "patches/target/out/checked-either" }
```

This changes your application's direct dependency. If another crate also depends on `either`, see [Publishing related crates](#publishing-related-crates).

To publish the edited crate, run `cargo publish --manifest-path patches/target/out/checked-either/Cargo.toml` and replace `path` with `version = "0.1.0"`.

## Editing across files

Inside `patch`, `sources.edit` and `sources.read` resolve names using the package's modules and Cargo dependencies. An edit to one file is visible when you edit another. To select a particular target, such as the build script, call `sources.target(upstream.build_script()?)?` first.

If a build script normally writes a module to `OUT_DIR`, you can [supply just the declarations](editing.md#supplying-declarations) your edit needs.

```rust
let generated = Source::parse("pub struct Id(pub u32);", upstream.edition()?)?;
sources.edit("src/worker.rs", |source| {
    source.add_source("schema", &generated);
    source.select(item("Worker::run").if_expr())?
        .control_flow().extract("fn check(id: crate::schema::Id)", &["id"])
})?;
```

## Publishing related crates

Suppose `engine` depends on `adapter`, which depends on `either`. Publishing `checked-either` alone won't change what `adapter` uses. `Workspace::derive` finds the intermediate crates and rewrites their dependencies so you can publish the whole group.

In `patches/Cargo.toml`, replace the dependency on `either` with a direct dependency on `engine`. This lets override include dependencies that only appear when a feature of `engine` is enabled.

```rust
let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/out");
let engine = Package::load(env!("CARGO_MANIFEST_PATH"))?.dependency("engine")?;
let adapter = engine.dependency("adapter")?;
let either = adapter.dependency("either")?;
let workspace = r#override::Workspace::derive(&[engine], &[either], "0.1.0", |p| {
    format!("checked-{}", p.data().name)
})?;

workspace.patch(out, |dir| {
    for (name, sources) in dir.members() {
        if name == "checked-either" {
            sources.edit("src/lib.rs", mark_either)?;
        }
    }
    Ok(())
})?;
```

`dir.members()` visits `checked-either`, `checked-adapter`, then `checked-engine`. When you edit a crate, you can already refer to declarations you changed in its dependencies. Within the group, Cargo uses local paths for development and exact versions for publication.

Commands you run in `dir.directory()` see the edited packages and any changes you make to the root `Cargo.toml` with `dir.manifest(...)`. To start from an upstream lockfile, copy it to `dir.path("Cargo.lock")?` and run `cargo update --workspace` there. If the command fails and you return an error, the previous output stays intact.

`derive` follows normal and build dependencies. To include a crate used only by tests, list it alongside `engine` in the first argument. If your patch adds a dependency on another member, `workspace.dependency(&package)` gives you its manifest entry.

Run `cargo publish --workspace` from the generated workspace. For a working example, see [how override builds its own dependencies](../patches/src/main.rs).

## Supplying your own sources

If you already prepare your own sources, `sync(staged, output)` updates the entire output directory, removing extra files. Use `sync_workspace` when the output also contains files that other tools maintain.

```rust
r#override::sync_workspace(staged, output, ["engine", "crates/adapter"])?;
```

In this example, override removes any extra files in `engine/` and `crates/adapter/`. Elsewhere, it tracks individual files in `.override-source`. If you stop generating `.cargo/config.toml`, the next run removes it and leaves your own `.cargo/local.toml` alone.

`sync` and `sync_workspace` work with default features disabled. They move changed files out of `staged`, so use a temporary directory on the same filesystem as `output`.

## Using an existing metadata graph

`Package::from_metadata` uses the dependency graph you supply. If you plan to derive a workspace, include all the features you intend to ship.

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
