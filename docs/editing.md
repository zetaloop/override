# Editing Rust

Parse a file with `Source::parse` and its Rust edition, then select the code to edit. Each query sees the result of the previous edit, and `source.to_string()` returns the edited source. Disable the crate's default features if you only use the editor.

## Selecting a target

In the [command dispatcher example](../examples/edit.rs), this query selects the `match` inside `dispatch` that handles `Command::Print`:

```rust
item("upstream::dispatch")
    .match_expr()
    .has(arm("Command::Print"))
```

Each step searches within the matches of the previous step. `item`, `call` and `arm` can also start a query as free functions, and `root()` starts from the current scope.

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

Declaration and expression parts have dedicated steps:

```rust
item("State").field("value")
item("dispatch").parameter("command")
item("Command").variant("Repeat")
item("dispatch").generic("T")
item("dispatch").attribute("inline")
```

`attribute` accepts an attribute path such as `"inline"` or full contents such as `"cfg(feature = \"active\")"`. `body()` selects the body of a function, closure, loop or match arm; `condition()` selects an `if` or `while` condition, a `for` iterable or a match guard; `value()` selects an initializer or enum discriminant.

### Narrowing a query

`has(query)` keeps objects that contain a match. `child(query)` restricts the search to the nearest structural level:

```rust
item("run").body().child(root().binding("message"))
```

`and(query)` intersects two queries, `not(query)` excludes matches, and `or(query)` combines results without duplicates. `cfg(r#"feature = "execute""#)` scopes a query and its edit to configurations where that predicate holds, such as `root().cfg(r#"feature = "execute""#).item("run")`.

Queries can also filter by trait implementation, declared type or referenced symbol:

```rust
item("Buffer::write").implementing("Write")
item("State").field("value").of_type("u32")
item("run").if_expr().references("self.ready")
```

`select` requires a single match; add an enclosing item or filter when a query is ambiguous. `Selected::text()` returns the matched snippet.

### Macro inputs

Queries descend into macro arguments that parse as Rust items, statements or comma-separated expressions:

```rust
source
    .select(
        item("check")
            .macro_call("assert_eq")
            .call("calculate"),
    )?
    .redirect("patched::calculate")?;
```

This rewrites `calculate(x)` inside `assert_eq!(calculate(x), expected())`.

## Associating declarations

Parameter and field names are resolved through visible declarations, module paths, imports, type aliases, enclosing `impl` blocks and local bindings.

When source spans multiple files, set the current module path and attach sibling files for lookup:

```rust
source.set_module("runtime::worker")?;
source.add_source("runtime::shared", &shared);
```

`add_source` supplies declarations for resolution without modifying the attached `Source`.

### Named call arguments

`argument("name")` locates a call argument by its parameter name in the callee's declaration:

```rust
source
    .select(item("run").call("dispatch").argument("on_ready").closure())?
    .wrap("decorate(context, _)")?;
```

When the callee is declared outside the available source, attach a parsed declaration with `declared_by`:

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

`argument("self")` selects the receiver of a method or qualified call; calling `remove()` on it converts `state.snapshot()` into a qualified associated-function call. For destructured parameters such as `fn draw((x, y): (i32, i32))`, select the parameter declaration to target the corresponding call argument:

```rust
let point = api.declaration(item("draw").parameter("x"))?;
caller.select(call("draw").argument(&point))?.set_value("origin")?;
```

### Interface and layout descriptions

`describe` supplies external type aliases or declarations for resolution:

```rust
source.describe("type Outcome<T> = std::result::Result<T, Error>;")?;
```

It also accepts tuple-struct patterns to assign field names by position:

```rust
source.describe("Pair(left, right)")?;
source.select(item("Pair").field("right"))?.set_type("u16")?;
```

## Editing declarations and values

Editing methods take the Rust syntax fragment to insert or replace:

```rust
source.select(item("State"))?.add_field("pub(crate) shared: Shared")?;
source.select(item("State").field("value"))?.set_type("u64")?;
source.select(item("run"))?.set_visibility("pub(crate)")?;
source.select(item("run"))?.add_attribute("#[inline]")?;
```

| Operation | Input and effect |
| :--- | :--- |
| `rename("name")` | Renames a declaration or import alias |
| `set_binding("mut value")` | Replaces a pattern, such as `"mut value"` or `"_"` |
| `set_visibility("pub(crate)")` | Sets declaration visibility; `""` makes it private |
| `add_attribute("#[inline]")` | Adds an attribute before a declaration |
| `add_field("field: Type")` | Adds a struct, variant or record-expression field |
| `add_variant("Repeat { count: usize }")` | Adds an enum variant |
| `add_parameter("context: &Context")` | Adds a function or closure parameter |
| `add_generic("T: Send")` | Adds a generic parameter |
| `set_bounds("Send + Sync")` | Replaces bounds on a parameter, trait or type alias |
| `add_bound("Sync")` | Appends a bound |
| `set_where_clause("where T: Clone")` | Sets the `where` clause; `""` removes it |
| `set_type("u64")` | Replaces a type annotation |
| `set_return_type("Result<()>")` | Sets a function or closure return type |
| `set_signature("pub fn run(input: &Input)")` | Replaces a function header while keeping its body and attributes |
| `remove()` | Removes the selected item, member, argument, statement or region |

`add_field` accepts `"field: Type"` for named fields, `"Type"` for tuple fields, and `"field: value"` on record expressions. `rename` edits only the declaration or alias; use [symbol redirection](#redirecting-symbols-and-calls) to update call sites and references.

`set_value` replaces an expression or sets a binding initializer, constant default or enum discriminant, while `set_condition` updates a loop, conditional or guard expression:

```rust
source
    .select(item("make_state").record("State").field("value"))?
    .set_value("compute_value()")?;
source.select(item("LIMIT"))?.set_value("64")?;
source.select(item("run").while_loop())?.set_condition("self.ready()")?;
```

`add_rest()` appends `..` to a record, tuple or slice pattern:

```rust
source.select(item("run").pattern("State"))?.add_rest()?;
```

### Adding members and choosing their position

Members are inserted in idiomatic order, such as after `self`, after lifetime parameters or before a trailing catch-all arm. Use `at` to pick an explicit anchor within the selected object:

```rust
source
    .select(item("dispatch").match_expr().has(arm("Command::Print")))?
    .at(arm("Command::Quit").before())
    .add_arm("Command::Repeat { message, count } => repeat(message, count)")?;
```

`at` works with attributes, fields, variants, parameters, generics, call arguments, imports and mounted modules:

```rust
source.select(item("run").call("dispatch"))?.add_argument("context")?;
source.select(root())?.add_use("use crate::support::Context;")?;
source.select(root())?.mount_module("mod support", &support_path)?;
```

`mount_module` inserts a module declaration with a `#[path = ...]` attribute; pass `"pub mod support"` to make it public.

## Redirecting symbols and calls

`redirect` points a single call, macro invocation or import at a new path:

```rust
source
    .select(item("run").call("calculate"))?
    .redirect("crate::support::calculate")?;
```

Existing generic arguments are preserved unless the new path provides its own. Method calls can be redirected to another method name; use [`forward`](#forwarding-and-wrapping) to route a method call to a free function.

Ending a query with `symbol` updates every reference to that declaration in the selected scope:

```rust
source.select(root().symbol("State"))?.redirect("crate::shared::State")?;
```

Attach `declared_by` when the symbol name is ambiguous.

## Reusing upstream logic

### Forwarding and wrapping

`forward` passes extra context arguments followed by the receiver and original arguments to a helper:

```rust
source
    .select(item("Runtime::run").call("block_on"))?
    .forward("crate::support::block_on", &["context"])?;
```

`wrap` substitutes the selected expression or body at `_` inside a template expression:

```rust
source.select(call("register").argument("callback"))?.wrap("decorate(world, _)")?;
source.select(item("read").body())?.wrap("with_lock(lock, || _)")?;
source.select(item("load").body())?.wrap("timed(async { _ }).await")?;
```

When the wrapped region returns from the outer function or exits an enclosing loop, extract it with [`control_flow()`](#carrying-control-flow) instead.

### Selecting a region

Functions, loops, match arms and closure bodies can be selected directly. To target a slice of statements inside a block, define a `region` from two boundary queries:

```rust
let region = item("run").body().region(
    root().binding("name").before(),
    call("report").before(),
);
```

`before()` and `after()` mark the outer edges of the matched object, including a statement's semicolon or a binding's enclosing `let` statement; `start()` and `end()` mark the inner edges of its body.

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

`extract` places the new helper next to the enclosing function, inside the same `impl` or `trait` when applicable, and replaces the selection with a call passing `arguments` (omitting `self`, which comes from the receiver). An `async` helper signature generates an `.await` call.

Local `use` imports needed by the extracted code are brought into the helper automatically. When a trait method call's receiver type is not declared in `source`, bind the method before extracting so the required trait import is known:

```rust
source.bind_method(
    item("run").if_expr().call("score"),
    "<api::Buf as api::Score>::score",
)?;
source.select(item("run").if_expr())?
    .extract("fn base(active: bool) -> u8", &["active"])?;
```

### Carrying control flow

Place control-flow modifiers before `extract`:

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

`control_flow()` carries `return`, `break` and `continue` jumps that leave the selection through `core::ops::ControlFlow` (generating an exit enum such as `ParseItemExit` when multiple exit kinds are present) and replays them at the call site. `propagate()` wraps the helper's result in the enclosing `Result`, `Option` or `ControlFlow` container and appends `?` to the call; combining both produces a return type such as `Result<ControlFlow<Exit, Output>, Error>`.

A macro's `return Err(e)` can use the helper's error channel when `?` on the generated call returns the same error from the enclosing function.

The helper signature describes the normal return. If an exit can borrow either of two inputs, their parameters can share a lifetime, or the signature can name a result lifetime with bounds such as `where 'a: 'r, 'b: 'r`.

Standard library macros are built in, [prepared sources](patches.md#editing-across-files) resolve macros across Cargo dependencies, and standalone `Source` instances can register macro crates with `source.add_dependency("telemetry", library)?`.

`add_dependency` also accepts Rust source text in the caller's edition, for example `source.add_dependency("wire", "pub struct Id(pub u32);")?`. Pass a parsed `Source` for another edition.

### Returning local bindings

`outputs` returns variables declared inside the extracted region that are still used afterward:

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

The call site binds the returned values as `let (name, mut count) = parse_name(raw);`. Prefix entries that remain mutable in the caller with `mut`. When the region also produces an expression value, that value precedes the listed outputs in the returned tuple, and `control_flow()` or `propagate()` wraps the combined return type.

## Runnable example

[examples/edit.rs](../examples/edit.rs) adds a `Repeat` command to a dispatcher by extracting `Print`'s output logic into `write_line`:

```sh
cargo run --example edit | rustc --edition 2024 --crate-name dispatcher -
./dispatcher Hello 2
```
