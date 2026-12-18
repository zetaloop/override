# override

override lets you patch a Rust dependency by naming the code you want to change. This example changes the `value` field of `State` from `u32` to `u64`.

```rust
use r#override::{Edition, Result, Source, item};

fn main() -> Result<()> {
    let mut source = Source::parse("struct State { value: u32 }", Edition::Edition2024)?;
    source.select(item("State").field("value"))?.set_type("u64")?;
    println!("{source}");
    Ok(())
}
```

If you already have a [compatible replacement library](docs/replacements.md#providing-a-replacement), you can try it in a single Cargo build.

```sh
cargo binstall override
override with --path ../my-runtime -- build
```

## Documentation

- [Edit Rust source](docs/editing.md) or [see how to add a command to a dispatcher](examples/edit.rs).
- [Generate and publish patched crates](docs/patches.md), including crates that depend on each other.
- [Replace a dependency](docs/replacements.md) across a project's dependency graph.
