# Replacing a dependency

When an application and its dependencies use Tokio, you can build them against a compatible runtime under the same `tokio` crate name. To test a local checkout for a single command:

```sh
override with --path ../my-runtime -- install my-app
```

To enable a published replacement across Cargo builds in your user configuration:

```sh
override enable my-runtime@0.2.0
cargo build
```

Omit `@0.2.0` to let Cargo pick the version, or pass `my-runtime --git <url> --rev <commit>` for a Git dependency. `override list` prints active replacements and `override disable my-runtime` removes one.

If a project's lockfile pins a different `tokio` version, run `cargo update -p tokio --precise <version>` to align it with the version declared by the replacement; see Cargo's [`[patch]` rules](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html#the-patch-section).

## Providing a replacement

In the replacement crate's `Cargo.toml`, declare the upstream package and version(s) it implements:

```toml
[package.metadata.override]
replaces = [{ package = "tokio", version = "1.54.1" }]
```

Downstream crates continue to import `tokio::spawn` and enable features such as `tokio/rt` against `my-runtime`. Add multiple entries to `replaces` to cover several upstream versions.

Each entry also accepts `git` when replacing a Git dependency, `lib` when the upstream crate uses a custom library target name, and `module` when the replacement exposes the upstream API from a public submodule rather than its crate root.
