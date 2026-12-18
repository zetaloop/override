# Editing Rust

Pass the source text and its Rust edition to `Source::parse`. Each query sees the result of the previous edit, and `source.to_string()` returns the edited source. The editor works with default features disabled.

## Selecting a target

In the [command dispatcher example](../examples/edit.rs), `has` selects the whole `match` expression containing the `Print` arm.

```rust
item("upstream::dispatch")
    .match_expr()
    .has(arm("Command::Print"))
```

Start with `item`, `call` or `arm`, or use `root()` for the current scope. Each step searches within the previous results. `select` requires a single match.

| Selection | Meaning |
| :--- | :--- |
| `item("State")`, `item("Runtime::run")` | A named declaration or qualified member |
| `implementation("Runtime")` | An implementation block for a type |
| `call("dispatch")` | A function or method call |
| `macro_call("assert_eq")` | A macro invocation |
| `import("std::io::Write")` | An import path |
| `record("State")` | A record expression |
| `pattern("Command::Repeat")`, `pattern("[first, ..]")` | A destructuring pattern |
| `arm("Command::Print")`, `arm("Some(x) if x > 0")` | A match arm, optionally with its guard |
| `binding("message")` | A binding in a pattern |
| `for_loop()`, `while_loop()`, `loop_expr()` | A loop |
| `if_expr()`, `match_expr()`, `closure()` | A conditional, match or closure |
| `body()` | The body of a function, closure, loop or match arm |
| `condition()` | An `if` or `while` condition, the iterable in a `for` loop or a match guard |
| `value()` | An initializer or enum discriminant |

You can select a specific part of a declaration by name.

```rust
item("State").field("value")
item("dispatch").parameter("command")
item("Command").variant("Repeat")
item("dispatch").generic("T")
item("dispatch").attribute("inline")
```

`attribute` accepts either a path such as `"inline"` or the full contents of the attribute, such as `r#"cfg(feature = "active")"#`.

### Narrowing a query

Use `child` to find a binding directly in the function body, skipping nested blocks.

```rust
item("run").body().child(root().binding("message"))
```

`and(query)` keeps matches common to both queries, `not(query)` excludes matches, and `or(query)` combines results without duplicates.

If two definitions of `run` differ by a `#[cfg]` attribute, `root().cfg(r#"feature = "execute""#).item("run")` selects the one available with `execute` enabled. Other features remain unspecified.

You can also filter by trait, type or reference.

```rust
item("Buffer::write").implementing("Write")
item("State").field("value").of_type("u32")
item("run").if_expr().references("self.ready")
```

To inspect the match before editing, use `source.select(query)?.text()`.

### Macro inputs

You can edit macro arguments that parse as Rust items, statements or comma-separated expressions. For example, this changes only `calculate` in `assert_eq!(calculate(x), expected())`.

```rust
source
    .select(
        item("check")
            .macro_call("assert_eq")
            .call("calculate"),
    )?
    .redirect("patched::calculate")?;
```

## Supplying declarations

override uses rust-analyzer to resolve names, types, methods and macros. Standard library declarations are built in. When you [edit a package](patches.md#editing-across-files), override also reads its modules and uses Cargo to find its dependencies.

For a standalone `Source`, you can provide missing declarations directly. Use the dependency name as it appears in the Rust code, even if the package has a different name.

```rust
source.set_module("runtime::worker")?;
source.add_source("runtime::shared", &shared);
source.add_dependency("wire", "pub struct Id(pub u32);")?;
source.add_dependency("telemetry", &library)?;
```

`add_source` and `add_dependency` make declarations available to queries without inserting them into the edited file. A dependency supplied as text uses the caller's Rust edition.

### Named call arguments

`argument("on_ready")` finds the argument by its parameter name in the declaration of `dispatch`, even if the parameter order changes.

```rust
source
    .select(item("run").call("dispatch").argument("on_ready").closure())?
    .wrap("decorate(context, _)")?;
```

If the source for `dispatch` is unavailable, you can supply its signature with `declared_by`.

```rust
use r#override::Declaration;

let dispatch = Declaration::parse(
    "fn dispatch(on_error: ErrorHandler, on_ready: ReadyHandler)",
    source.edition(),
)?;

source
    .select(
        item("run")
            .call("dispatch")
            .declared_by(&dispatch)
            .argument("on_ready")
            .closure(),
    )?
    .wrap("decorate(context, _)")?;
```

`Source::declaration(query)` and `Selected::declaration()` extract a `Declaration` from parsed code for `declared_by`.

Removing `argument("self")` from `state.snapshot()` produces a qualified call to `snapshot` without the receiver.

For `fn draw((x, y): (i32, i32))`, selecting the parameter by `x` lets you replace the entire tuple at the call site.

```rust
let point = api.declaration(item("draw").parameter("x"))?;
caller.select(call("draw").argument(&point))?.set_value("origin")?;
```

### Tuple field names

`field("right")` can identify a tuple field from a getter such as `fn right(&self) -> u16 { self.1 }`. If there is no getter, give the fields names with `describe`.

```rust
source.describe("Pair(left, right)")?;
source.select(item("Pair").field("right"))?.set_type("u16")?;
```

`describe` also adds declarations to the current module, such as `type Outcome<T> = std::result::Result<T, Error>;`.

### Method calls

override uses the receiver's type to resolve a method call. If that type is unavailable, `bind_method` lets you specify the method explicitly.

```rust
source.bind_method(
    item("run").if_expr().call("score"),
    "<api::Buf as api::Score>::score",
)?;
```

Redirection and extraction then treat the call as that method, including the trait import it needs.

## Editing declarations and values

| Operation | Input and effect |
| :--- | :--- |
| `rename("name")` | Renames a declaration or import alias |
| `set_binding("mut value")` | Replaces a pattern, such as `"mut value"` or `"_"` |
| `set_visibility("pub(crate)")` | Sets visibility. Use `""` for a private declaration. |
| `add_attribute("#[inline]")` | Adds an attribute before a declaration |
| `add_field("field: Type")` | Adds a struct, variant or record-expression field |
| `add_variant("Repeat { count: usize }")` | Adds an enum variant |
| `add_parameter("context: &Context")` | Adds a function or closure parameter |
| `add_generic("T: Send")` | Adds a generic parameter |
| `set_bounds("Send + Sync")` | Replaces bounds on a parameter, trait or type alias |
| `add_bound("Sync")` | Appends a bound |
| `set_where_clause("where T: Clone")` | Sets the `where` clause. Use `""` to remove it. |
| `set_type("u64")` | Replaces a type annotation |
| `set_return_type("Result<()>")` | Sets a function or closure return type |
| `set_signature("pub fn run(input: &Input)")` | Replaces a function header while keeping its body and attributes |
| `remove()` | Removes the selected item, member, argument, statement or region |

`add_field` accepts `"field: Type"` for named fields, `"Type"` for tuple fields, and `"field: value"` on record expressions.

`rename` edits only the declaration or alias. Use [symbol redirection](#redirecting-symbols-and-calls) to update call sites and references.

`set_value` replaces an expression or sets a binding initializer, constant default or enum discriminant. `set_condition` changes an `if` or `while` condition, the iterable in a `for` loop or a match guard.

```rust
source
    .select(item("make_state").record("State").field("value"))?
    .set_value("compute_value()")?;
source.select(item("LIMIT"))?.set_value("64")?;
source.select(item("run").while_loop())?.set_condition("self.ready()")?;
```

`add_rest()` appends `..` to a record, tuple or slice pattern, for example when an upstream struct gains a field.

### Adding members and choosing their position

By default, a new match arm goes before a final catch-all arm. To put it before a particular arm, use `at`.

```rust
source
    .select(item("dispatch").match_expr().has(arm("Command::Print")))?
    .at(arm("Command::Quit").before())
    .add_arm("Command::Repeat { message, count } => repeat(message, count)")?;
```

You can also insert an argument before `callback` even if its position changes between upstream versions.

```rust
source
    .select(item("run").call("dispatch"))?
    .at(root().argument("callback").before())
    .add_argument("context")?;
```

`at` also works with attributes, fields, variants, parameters, generics, imports and module declarations.

`mount_module` uses `#[path = ...]` to load a module from a file you provide.

```rust
source.select(root())?.mount_module("mod support", &support_path)?;
source.select(root())?.add_use("use crate::support::Context;")?;
```

## Redirecting symbols and calls

`redirect` changes the path in one call, macro invocation or import.

```rust
source
    .select(item("run").call("calculate"))?
    .redirect("crate::support::calculate")?;
```

The call keeps its generic arguments unless the new path provides its own. For a method call, `redirect` changes the method name. Use [`forward`](#forwarding-and-wrapping) to call a free function instead.

To update every reference to a declaration in the selected scope, end the query with `symbol`.

```rust
source.select(root().symbol("State"))?.redirect("crate::shared::State")?;
```

Attach `declared_by` when the symbol name is ambiguous.

## Reusing upstream logic

### Forwarding and wrapping

To change `runtime.block_on(future)` into `crate::support::block_on(context, runtime, future)`, use `forward`.

```rust
source
    .select(item("Runtime::run").call("block_on"))?
    .forward("crate::support::block_on", &["context"])?;
```

In a `wrap` template, `_` stands for the selected expression or body.

```rust
source.select(call("register").argument("callback"))?.wrap("decorate(world, _)")?;
source.select(item("read").body())?.wrap("with_lock(lock, || _)")?;
source.select(item("load").body())?.wrap("timed(async { _ }).await")?;
```

In `with_lock(lock, || _)`, a `return` in the inserted body now returns from the closure. To preserve a return from the enclosing function or a jump to an outer loop, use [`extract` with `control_flow()`](#carrying-control-flow).

### Selecting a region

Use `region` to select consecutive statements in a block. This example starts with the statement that binds `name` and stops just before the call to `report`.

```rust
let region = item("run").body().region(
    root().binding("name").before(),
    call("report").before(),
);
```

For a binding, `before()` and `after()` refer to the entire `let` statement, including its semicolon. For an object with a body, `start()` and `end()` refer to positions just inside the body.

`retain()` keeps only the selected statement or region inside its enclosing block and deletes the surrounding statements.

### Extracting a function

```rust
source
    .select(item("Runtime::run").arm("Mode::Active"))?
    .extract(
        "fn run_active(&mut self, input: &Input) -> usize",
        &["input"],
    )?;
```

`extract` defines `run_active` next to `run` in the same `impl` or `trait` and replaces the arm body with a call to the helper. The signature includes `&mut self`, but the argument list only needs `input` because override supplies the receiver.

override copies any local imports the helper needs. If the signature declares an `async fn`, the generated call includes `.await`.

### Carrying control flow

Suppose a loop body uses `continue` to skip an item and `?` to return a parsing error. The helper signature describes what the body returns when it finishes normally.

```rust
source
    .select(item("Parser::parse").for_loop().body())?
    .control_flow()
    .propagate()
    .extract(
        "fn parse_item(&self, text: &str, output: &mut Vec<i32>)",
        &["text", "output"],
    )?;
```

`control_flow()` keeps `return`, `break` and `continue` in the caller. Here the helper returns `ControlFlow::Break(())` to tell the caller to execute `continue` in the original loop. For multiple kinds of exit, override generates an enum such as `ParseItemExit`.

`propagate()` adds `?` to the call and uses the enclosing function's `Result`, `Option` or `ControlFlow` for the helper's return type. With both options, the helper can return a type such as `Result<ControlFlow<Exit, Output>, Error>`.

If a macro itself returns `Err(e)` or `None`, `propagate()` can preserve that early return when `?` at the call site has the same effect. The macro invocation stays in the helper.

If an exit can borrow either of two inputs, their parameters can share a lifetime, or the signature can name a result lifetime with bounds such as `where 'a: 'r, 'b: 'r`.

### Returning local bindings

Use `outputs` when the caller still needs variables declared inside the extracted region.

```rust
fn prepare(raw: &str) -> usize {
    let name = raw.trim().to_owned();
    let mut count = name.len();
    count += 1;
    report(&name, count);
    count += 1;
    count
}
```

```rust
source
    .select(item("prepare").body().region(
        root().start(),
        call("report").before(),
    ))?
    .outputs(["name", "mut count"])
    .extract(
        "fn parse_name(raw: &str) -> (String, usize)",
        &["raw"],
    )?;
```

The caller now binds the result as `let (name, mut count) = parse_name(raw);`. The `mut` in `outputs` lets the caller increment `count` again after `report`.

If the region also produces an expression value, that value comes first in the tuple. `control_flow()` and `propagate()` apply to the tuple as a whole.

## Runnable example

[examples/edit.rs](../examples/edit.rs) adds a `Repeat` command to a dispatcher by extracting `Print`'s output logic into `write_line`.

```sh
cargo run --example edit | rustc --edition 2024 --crate-name dispatcher -
./dispatcher Hello 2
```
