# Editing Rust

Parse a file with `Source::parse` and its Rust edition, then select the code to edit. Each query sees the result of the previous edit. `source.to_string()` gives you the edited file. If you use only the editor, you can disable the crate's default features.

## Selecting a target

In the [command dispatcher example](../examples/edit.rs), this query finds the `match` inside `dispatch` that handles `Command::Print`:

```rust
item("upstream::dispatch")
    .match_expr()
    .has(arm("Command::Print"))
```

Each step searches within the results of the previous one. `item`, `call` and `arm` can also start a query as free functions, and `root()` starts from the current scope.

| Selection | Meaning |
| :--- | :--- |
| `item("State")`, `item("Runtime::run")` | A named declaration or qualified member |
| `implementation("Runtime")` | An implementation for a type |
| `call("dispatch")` | A function or method call |
| `macro_call("assert_eq")` | A macro invocation |
| `import("std::io::Write")` | An import path |
| `record("State")` | A record construction |
| `pattern("Command::Repeat")`, `pattern("[first, ..]")` | A destructuring pattern by constructor path, or an exact pattern |
| `arm("Command::Print")`, `arm("Some(x) if x > 0")` | A match arm by pattern, optionally including its guard |
| `binding("message")` | A binding in a pattern |
| `for_loop()`, `while_loop()`, `loop_expr()` | A loop |
| `if_expr()`, `match_expr()`, `closure()` | A conditional, match or closure |

Parts of an object have their own steps:

```rust
item("State").field("value")
item("dispatch").parameter("command")
item("Command").variant("Repeat")
item("dispatch").generic("T")
item("dispatch").attribute("inline")
```

`attribute` takes an attribute path, such as `"inline"`, or the full attribute contents, such as `"cfg(feature = \"active\")"`. `body()` selects the body of a function, closure, loop or match arm. `condition()` selects an `if` or `while` condition, a `for` iterable or a match guard's condition.

### Narrowing a query

`has(query)` keeps objects that contain a match. `child(query)` looks only at the nearest structural level instead of all descendants:

```rust
item("run").body().child(root().binding("message"))
```

`and(query)` keeps objects that also match the second query; `not(query)` excludes them. `or(query)` merges results without duplicates.

`root().cfg(r#"feature = "execute""#).item("run")` searches for `run` in configurations where the current crate enables `execute`. Other features remain unspecified. The condition applies to this selection and its edit; the next query starts with the full source again.

You can also narrow a query by trait, declared type or reference:

```rust
item("Buffer::write").implementing("Write")
item("State").field("value").of_type("u32")
item("run").if_expr().references("self.ready")
```

`implementing` selects an implementation of the named trait, its members and expressions within those members. A local function has its own declaration. `of_type` compares declared types using the available declarations. `references` checks whether the object mentions a path or field expression.

`select` reports an error unless exactly one object matches. Add an enclosing declaration or a filter to narrow an ambiguous query. `Selected::text()` shows what matched.

### Macro inputs

Queries also search macro inputs that parse as Rust items, statements or comma-separated expressions:

```rust
source
    .select(
        item("check")
            .macro_call("assert_eq")
            .call("calculate"),
    )?
    .redirect("patched::calculate")?;
```

This changes `calculate(x)` inside `assert_eq!(calculate(x), expected())`. Queries see the macro's input: the same call can be selected inside `stringify!`, even though that macro produces a string.

## Associating declarations

Parameter and field names are matched using the visible declarations, module paths, imports, aliases, enclosing implementations and local bindings.

For source spread across files, set the current module and add the other files as context:

```rust
source.set_module("runtime::worker")?;
source.add_source("runtime::shared", &shared);
```

`add_source` only provides declarations for lookup; edits still apply to `source` alone.

### Named call arguments

`argument("name")` uses the called function's declaration to find the argument for that parameter:

```rust
source
    .select(item("run").call("dispatch").argument("on_ready").closure())?
    .wrap("decorate(context, _)")?;
```

For a function outside the available source, supply its declaration directly:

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

`Source::declaration(query)` and `Selected::declaration()` take a declaration from parsed source instead. `declared_by` attaches such a declaration to a call or symbol query.

For conditional parameters, `argument` uses the attributes and order at the declaration and call site. A required last parameter still identifies the last argument when a preceding parameter is omitted. If the same argument could belong to two different parameters, the query reports the ambiguity.

`argument("self")` selects `state` in `state.snapshot()` or `&state` in `State::snapshot(&state)`. Use `set_value` to replace either expression. When converting a method to an associated function, `remove` drops the receiver and qualifies the call with its owning type and trait. An already qualified call keeps its path.

For `fn draw((x, y): (i32, i32))`, the call `draw(point)` has one argument. Select the parameter from the API source to replace that whole argument in the caller:

```rust
let point = api.declaration(item("draw").parameter("x"))?;
caller.select(call("draw").argument(&point))?.set_value("origin")?;
```

### Interface and layout descriptions

`describe` adds declarations that the source does not contain:

```rust
source.describe("type Outcome<T> = std::result::Result<T, Error>;")?;
```

It also accepts record and tuple-struct patterns with named bindings, which give names to positional fields:

```rust
source.describe("Pair(left, right)")?;
source.select(item("Pair").field("right"))?.set_type("u16")?;
```

For `struct Pair(u8, u8);`, the description assigns `left` and `right` to the two field positions. A getter that directly returns `self.1` or `&self.1` also names that field.

## Editing declarations and values

Each editing method takes the Rust fragment it inserts or replaces:

```rust
source.select(item("State"))?.add_field("pub(crate) shared: Shared")?;
source.select(item("State").field("value"))?.set_type("u64")?;
source.select(item("run"))?.set_visibility("pub(crate)")?;
source.select(item("run"))?.add_attribute("#[inline]")?;
```

| Operation | Input and effect |
| :--- | :--- |
| `rename("name")` | Changes a declaration name or import alias |
| `set_binding("mut value")` | Replaces a pattern, including a parameter or field's binding. Use `_` to ignore the value. |
| `set_visibility("pub(crate)")` | Changes declaration visibility; `""` selects private visibility |
| `add_attribute("#[inline]")` | Adds an attribute before the declaration header |
| `add_field("field: Type")` | Adds a named field, or a tuple field when given just its type. On a unit struct or variant, the first field determines the form. On a record expression, accepts an initializer such as `"field: value"` |
| `add_variant("Repeat { count: usize }")` | Adds an enum variant |
| `add_parameter("context: &Context")` | Adds a function or closure parameter |
| `add_generic("T: Send")` | Adds a generic parameter |
| `set_bounds("Send + Sync")` | Sets bounds on a parameter, trait or type alias |
| `add_bound("Sync")` | Appends a bound to the existing list |
| `set_where_clause("where T: Clone")` | Sets the where clause; `""` removes it |
| `set_type("u64")` | Replaces a selected type or an object's declared type |
| `set_return_type("Result<()>")` | Sets a function or closure's return type |
| `set_signature("pub fn run(input: &Input)")` | Replaces a function header, retaining its body and attributes |
| `remove()` | Removes the selected syntax or region, including its separator in a list |

`rename` changes only the declaration or alias. [Symbol redirection](#redirecting-symbols-and-calls) updates the references to it.

Values and conditions take expressions:

```rust
source
    .select(item("make_state").record("State").field("value"))?
    .set_value("compute_value()")?;
source.select(item("LIMIT"))?.set_value("64")?;
source.select(item("run").while_loop())?.set_condition("self.ready()")?;
```

`set_value` replaces an expression or sets an initializer, including a local binding's value, a constant parameter's default and an enum discriminant. Selecting a condition with `condition()` and replacing it with `set_value` has the same effect as `set_condition` on its owner.

Use `value()` to select an existing initializer or discriminant as an expression. For example, `.field("workspaces").value()` followed by `.wrap("Arc::new(_)")` wraps the original field value, including when the initializer uses field shorthand.

To let a record, tuple or slice pattern accept other fields or elements, add `..`:

```rust
source.select(item("run").pattern("State"))?.add_rest()?;
```

### Adding members and choosing their position

New items go where Rust's ordering expects them, such as after a receiver, after lifetime parameters or before a trailing `..`. `at` chooses a specific position:

```rust
source
    .select(item("dispatch").match_expr().has(arm("Command::Print")))?
    .at(arm("Command::Quit").before())
    .add_arm("Command::Repeat { message, count } => repeat(message, count)")?;
```

`at` also applies to attributes, fields, variants, parameters, generics, call arguments, imports and mounted modules. Its query searches within the selected object.

Without `at`, a new match arm goes before a trailing catch-all.

```rust
source.select(item("run").call("dispatch"))?.add_argument("context")?;
source.select(root())?.add_use("use crate::support::Context;")?;
source.select(root())?.mount_module("mod support", &support_path)?;
```

`mount_module` adds a module declaration with a `#[path = ...]` attribute; `"pub mod support"` makes it public. By default, new imports join the existing ones at the top and block items go before the final expression. An explicit position after that expression makes it a statement.

## Redirecting symbols and calls

`redirect` points a call, macro or import at a new target:

```rust
source
    .select(item("run").call("calculate"))?
    .redirect("crate::support::calculate")?;
```

Generic arguments on the call are kept unless the new target supplies its own. A method call can be redirected to another method name; to pass the receiver to a free function, use [`forward`](#forwarding-and-wrapping).

To update every reference to a declaration in a scope, end the query with `symbol`:

```rust
source.select(root().symbol("State"))?.redirect("crate::shared::State")?;
```

The name is resolved through the scope's declarations and imports, and every path and associated reference to that declaration is rewritten. When the name is ambiguous, `declared_by` identifies the declaration.

Redirecting `Meter::read` to `Meter::revised` changes both `m.read()` and `Meter::read(m)` to calls of `revised` in their original form.

A symbol selection covers the references and supports `redirect`. A declaration selection covers the declaration itself and supports edits such as `rename`, `set_visibility` and `remove`.

## Reusing upstream logic

### Forwarding and wrapping

Forward a call's receiver and arguments to a helper:

```rust
source
    .select(item("Runtime::run").call("block_on"))?
    .forward("crate::support::block_on", &["context"])?;
```

The helper receives the context arguments first, then the original receiver if any, then the original arguments. It inherits the call's generic arguments unless the helper path supplies its own.

`wrap` places the selected expression at `_` in a Rust expression. A function body or statement region fills the placeholder as a block:

```rust
source.select(call("register").argument("callback"))?.wrap("decorate(world, _)")?;
source.select(item("read").body())?.wrap("with_lock(lock, || _)")?;
source.select(item("load").body())?.wrap("timed(async { _ }).await")?;
```

For a region that returns from the surrounding function or breaks out of an enclosing loop, use [extraction with `control_flow()`](#carrying-control-flow).

### Selecting a region

Whole functions, loops, match arms and closure bodies can be extracted directly. For a run of statements, mark its start and end as a region:

```rust
let region = item("run").body().region(
    root().binding("name").before(),
    call("report").before(),
);
```

`before()` and `after()` refer to the edges of the selected object, including a statement's semicolon; for a binding, the edges of its `let` statement. `start()` and `end()` refer to the edges of the object's body or contents.

Both boundary queries search the current scope and must each match one object. The region must cover complete syntax and form a valid Rust body for extraction or wrapping.

A region depends on code order: code added upstream between its boundaries becomes part of it. Selecting a whole function, loop or branch avoids this when one already covers the reused code.

`retain()` keeps the selected statements in their block and removes the rest. For example, `source.select(region)?.retain()?` keeps the region above, including its comments. A single statement can be retained the same way.

### Extracting a function

```rust
source
    .select(item("Runtime::run").arm("Mode::Active"))?
    .extract(
        "fn run_active(&mut self, input: &Input) -> usize",
        &["input"],
    )?;
```

The signature defines the new helper, and `arguments` gives the expressions passed at the call site. For a helper with a `self` receiver, supply only the remaining arguments.

The helper goes next to the original function, in the same `impl` or trait if there is one. For a block-local helper, choose a name visible at the call site. An async signature makes the call awaited.

A local item can be used before its declaration. If extracting the declaration would change a reference left in the caller, the error identifies both locations. Select after the declaration to leave it in the caller. Imports in the selected code stay with their users: a grouped `use` can supply different names to the caller and the helper.

When the selected code relies on a local `use`, `extract` brings the required name into the helper. This includes traits used through method calls. If the supplied source leaves the target of `b.score()` unclear, the patch can name the method before extracting the surrounding `if`:

```rust
source.bind_method(
    item("run").if_expr().call("score"),
    "<api::Buf as api::Score>::score",
)?;
source.select(item("run").if_expr())?
    .extract("fn base(active: bool) -> u8", &["active"])?;
```

Here the helper needs `api::Score` in scope. For the inherent method on `Buf`, the binding is `api::Buf::score`.

The extracted code runs in its own function, so moves, borrows and drop order follow from the chosen signature, arguments and outputs.

### Carrying control flow

Options go before `extract`:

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

`control_flow()` handles `return`, `break` and `continue` that leave the selection: the helper reports the exit, and the call site performs it with the original label and value. Exits that stay within a loop or closure inside the selection are unchanged.

A single kind of exit uses `core::ops::ControlFlow` with its value directly. Several kinds use a generated enum named after the helper, such as `ParseItemExit`, with the helper's visibility.

`propagate()` keeps `?` working: the helper returns the enclosing `Result`, `Option` or `ControlFlow` type, and the call site applies `?`. Aliases and supplied declarations help determine that type.

Enable the `expand` Cargo feature when extraction depends on the bindings or control flow introduced by a macro. For example, `read()?` inside `writeln!(out, "{}", read()?)` can leave the selection, while `stringify!(return 7)` produces text. A return can be forwarded at the macro call itself when its input must stay intact. If that would change a binding, borrow or drop scope, the error identifies the call.

Standard library macro definitions are included. For a dependency, [prepared sources](patches.md#editing-across-files) provide the Cargo context. With an independent `Source`, use `source.add_dependency("telemetry", library)?` to make `library` available under its dependency name. Each library can supply its own dependencies; `$crate` refers to the library defining the macro.

The signature's return type is the helper's normal result. With both options in a function returning `Result`, a normal result `Output` becomes something like `Result<ControlFlow<Exit, Output>, Error>`. Exit value types come from the function's return type, the loop's type or the value's declaration.

### Returning local bindings

`outputs` lists variables declared in the extracted code that the rest of the function still uses:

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

Extract the declarations and the first increment, everything before `report`:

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

The call site receives them as:

```rust
let (name, mut count) = parse_name(raw);
```

Each entry is a variable name with an optional `mut`. It refers to the variable visible at the end of the region, which must be declared within the selection. `mut` is explicit because the variable may change in the helper, after the call, or both.

The helper's own variables can be edited with the same selectors. For example, extracting only `let mut count = 1;` into `seed` leaves all changes after the call, so the helper's variable no longer needs `mut`:

```rust
source.select(item("seed").binding("count"))?.set_binding("count")?;
```

One output is returned directly; several are returned as a tuple in the listed order. If the selected code also produces an expression value, that value comes first and replaces the original expression.

The signature's return type covers this whole result, wrapped by `control_flow()` and `propagate()` as above. Outputs are returned only on normal completion; early exits follow their control-flow path.

Variables declared before the selection come in through parameters and arguments; listing one in `outputs` is an error.

## Runnable example

[examples/edit.rs](../examples/edit.rs) adds a `Repeat` command to a dispatcher. It extracts `Print`'s write and flush operations into `write_line`, so both commands use the same output logic. Running the example prints the edited Rust source.

To compile that source and run the new command:

```sh
cargo run --example edit --features expand | rustc --edition 2024 --crate-name dispatcher -
./dispatcher Hello 2
```

The dispatcher prints `Hello` twice, each time on its own line.
