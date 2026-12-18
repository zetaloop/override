# Replacing a dependency

Suppose your application and several of its dependencies use Tokio. You can try a compatible runtime from a local checkout for one Cargo command, leaving all the `tokio` imports in place.

```sh
override with --path ../my-runtime -- install my-app
```

To use a published replacement across projects, enable it in your Cargo user configuration.

```sh
override enable my-runtime@0.2.0
cargo build
```

`@0.2.0` selects a specific release of `my-runtime`. Omit it to let Cargo choose, or use `my-runtime --git <url> --rev <commit>` for a Git dependency.

`override list` shows active replacements. `override disable my-runtime` removes the entry from your Cargo configuration.

## Providing a replacement

In `my-runtime/Cargo.toml`, declare which version of Tokio your library implements.

```toml
[package.metadata.override]
replaces = [{ package = "tokio", version = "1.54.1" }]
```

Cargo resolves `tokio` 1.54.1 to a crate that re-exports `my-runtime` and forwards features by name. For example, `tokio/rt` enables `my-runtime/rt`. You can list several upstream versions in `replaces`.

If the application still builds the original Tokio, check which version its lockfile selects. For the example above, run `cargo update -p tokio --precise 1.54.1` with the replacement enabled. Cargo's [patch rules](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html#the-patch-section) still apply.

| Optional field | Value |
| :--- | :--- |
| `git` | Repository URL for an upstream Git dependency |
| `lib` | Custom library name used by the upstream crate |
| `module` | Public module in your library that provides the upstream API |
