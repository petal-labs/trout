# File-based modules and declaration identity

This development-branch addendum specifies file ownership, name resolution, declaration identity, visibility and public re-exports as implemented in [#391](https://github.com/petal-labs/trout/issues/391). The [v0.1 specification](spec-v0.1.md) records the frozen grammar. For an introduction using a shipped package, see [File modules and imports](book/src/packages-and-workspaces.md#file-modules-and-imports).

## Which file owns a name?

For a package with `entry = "src/main.tr"`, the entry owns the empty module path. Use its parent directory as the base for module discovery. The entry's stem does not introduce a module. Resolve a dependency's files by the same rule using its own manifest. A workspace selects packages and shares a lockfile. Each member still has its own root.

| File relative to the manifest | Module within the package |
| --- | --- |
| `src/main.tr`, `src/main.spec.tr` | root |
| `src/response/json.tr`, `src/response/json.spec.tr` | `response::json` |
| `src/response/html/mod.tr`, `src/response/html/mod.spec.tr` | `response::html` |
| `src/response/` without `response.tr` or `response/mod.tr` | directory prefix through which child modules are reachable |

A module has at most one implementation file. Its optional specification has the same directory and stem with the suffix `.spec.tr`. Reject a specification with no implementation file, two owners such as `a/b.tr` and `a/b/mod.tr`, or an entry and a second file mapping to the empty path. Report both competing file paths on an ownership conflict. A paired spec and implementation contribute declarations under one owner and retain their individual spans. A `spec` block declares a spec with members. It cannot open a file module.

In loose-file mode, use the first input as entry, substituting its implementation if the input is a paired spec. Its parent directory is the source base. Extra explicit files under that base seed discovery and keep their file-derived paths. Passing the paired spec explicitly loads its implementation and vice versa. Import discovery works with just the entry argument. Deduplicate a file reached through multiple importers or also named on the command line. An import cycle is a check error with the ordered cycle of import spans. A diamond is valid. Recursion between functions in one module creates no module edge.

Interpret file separators structurally. Normalize `.` and resolve filesystem links before checking containment. Reject a file outside its source base, or two distinct module paths for the same physical file. Semantic segments use the case-sensitive Trout identifier spelling and file module names follow the base grammar's snake_case rule. Match actual directory entry spellings even on a case-insensitive host. A misspelling cannot silently bind on one platform. Never encode host separators, drive letters or absolute checkout paths in a module name.

## Resolving a use or a reference

With the example package layout above, the root entry can call both encoders.

```trout
use response::json as json
use response::html as html

fn main() ! IO {
    println(json::encode(41))
    println(html::encode(41))
}
```

A selective import such as `use response::json::encode as encode_json` makes `encode_json(41)` the same call as `json::encode(41)`.

1. A `use` path starts at the importing package's root, a **direct** dependency alias from its manifest, or the reserved toolchain root `std`. Resolve it independently of other `use` declarations and their order. A local root segment competing with a dependency alias is ambiguous. Diagnose both origins and rename one. A transitive dependency needs an explicit direct dependency or a public re-export. Forbid declaring, importing under the alias, or configuring a dependency as `std`.
2. Traverse exact segments. `use response::json` binds the module as `json`. `use response::json as j` binds it as `j`. `use response::json::encode as write` binds the selected value as `write`. A single-segment import can select a declaration in the package root. Importing a module introduces only that module binding. If the terminal segment denotes both a module and an item, reject the import as ambiguous even with an alias. An item import binds the spaces the item occupies. If it selects distinct declarations across spaces with no type/value context to choose one, reject it. Diagnostics identify the use and both candidate declarations or files.
3. In a reference, resolve the first name in the required space, from the innermost lexical scope out through parameters, module declarations and explicit imports. In a type position this includes type parameters. Use built-ins only after lexical lookup. A local binding can shadow an outer binding in its own space. Two declarations or imports introducing the same name in the same scope and space are an error with both spans, even when both imports have the same target. Type and value bindings can coexist when context selects one. A constructor belongs to its declared type.
4. For a qualified reference, first look for a lexical binding that can own members (a module, type or spec). If no such binding exists, look for a package-root module or a direct dependency by that name. Resolve `std` only to the toolchain. Thus a file's explicit module alias wins over an identically named dependency in expressions, while an import path always uses rule 1. A module alias fixes the module, a type fixes its associated members, and a spec fixes its spec members. If more than one binding at the winning scope can serve as the head, report ambiguity there. Resolve every remaining segment on that owner. For `v.m()` the checked receiver type determines the owner. A module import such as `use view` can bind the root module of that name directly. It introduces one local binding. When selecting a spec implementation include both the spec and concrete receiver. Diagnose an unresolved segment or ambiguous member at the use, before MIR. A valid free function with the same leaf never repairs a failed qualified call.
5. Type and value lookups in a paired specification use the defining module and the file's own explicit imports. Bind an implementation to the declared spec and member with the matching signature. Distinct modules can implement distinct specs with the same spelling. Duplicate bodies for one declaration are an error. Contract expressions, including references to ghost declarations, are resolved in their defining scope.

## Visibility and exports (P1)

A declaration with no visibility is accessible within its defining module, including its paired spec, implementation and module tests. A sibling or a nested child is a different module. `pub(package)` permits access throughout that resolved package. A second workspace member is another package. `pub` permits access through a public path from a dependent package. File module paths are traversable. Apply visibility to the selected declaration, each exposed member or field and each re-export. A public signature or contract may reference only dependencies visible to its consumers. A visible ghost function can describe a private field in its defining module. Consumers may use that function in contracts. Ghost declarations have no executable export. An exposed field or alias must use a type at least as visible as the field or alias. `trout query surface` lists public signatures. A visibility edit is checked when a dependent package next loads, including on a warm build.

`pub use response::json::Client as JsonClient` creates a public path to the original public type. A re-export cannot widen a restricted target. Resolve chains to their defining declaration, diagnose a cycle with its paths, and diagnose competing export names at both spans. An ordinary import is local to its file. Paired files can declare their own aliases independently.

`use response::json::{Client, encode as write}` introduces the same bindings as two single-item imports. Groups have a shared module prefix and may include per-item aliases and a trailing comma. Apply the same expansion to `pub use`. Report an error at the offending member. Imports must enumerate names explicitly.

## Identity across the toolchain

A declaration is identified by its resolved package identity, module segments, declaration space and kind, owner chain and declared name. An owner chain can include a type, enum, spec or a spec implementation for a concrete type. Two dependencies with identical source names can have distinct package identities. Multiple paths to one resolved dependency identify the same declaration. Renaming an import, moving a checkout, or changing enumeration order preserves identity. Moving a declaration to another module changes it.

The checker records the selected declaration on each use. Contracts, attributes and test selection bind to that declaration. The verifier tracks the declaration and the identities in its contract closure. MIR, layout, generated code and editor queries consume the same resolution. Keep syntax spans, display aliases, compact process-local handles, content fingerprints and canonical identity distinct. Persistent keys require a versioned encoding. Invalidate incompatible proof, spec-lock and object formats at cutover. An alias cannot alter an effect, root grant, proof verdict or external ABI. An external link/export name is an ABI property separate from a Trout path. Diagnose competing definitions of a single external symbol before linking.

## Resolution and migration examples

The fixture outputs below are decimal lines in call order. Flat controls use unique source names so the pre-series compiler can execute the same operations. The [benchmark corpus](../benchmarks/README.md#module-namespace-fixtures) tracks executable cases for [#224](https://github.com/petal-labs/trout/issues/224).

| Source or use | Required declaration or diagnostic | Baseline-compatible control |
| --- | --- | --- |
| Root calls `json::encode(41)`, `html::encode(41)` through aliases of `response::json`, `response::html` | JSON encoder prints 42, HTML encoder prints 43, in either declaration order | `json_encode`, `html_encode` |
| `json::Client::new()`, `html::Client::new()`, then `.read()` (#93) | Respective one-field and two-field types. JSON reader prints 7, HTML reader prints 11 | `JsonClient` and `HtmlClient` with their own constructors and readers |
| Dependency alias `web` points to the package above. Consumer imports `web::response::json as j` | `j::Client` is the dependency's JSON type | Direct path to the uniquely named public type |
| Both a module file `a/b.tr` and a declaration `b` in `a.tr`. A caller writes `use a::b as x` | Ambiguous import. Point to the import and both candidates. | Give the item a distinct name before importing |
| A file imports `response::json as web` and also depends on a package called `web` | `web::encode` in an expression selects the JSON module. `use web::encode as remote_encode` selects the dependency's root item | Use separate aliases for the two paths |
| `jsno::encode(41)` with a free `encode` in scope | Unknown qualifier `jsno` at the call | Direct call to the intended unique function |
| Loose `main.tr` uses `view` and calls `view::count()` (#222) | Load sibling `view.tr` and call its `count`. Missing `view` fails at the import | Supply both files explicitly with a unique `view_count` |
| User type `Box[Msg]` with field `items = 41` (#223) | Construction, parameter, field and return resolve to user `Box`. Incrementing `items` prints 42 | Rename user type to `Crate[Msg]` |
| Paired `a.spec.tr` and `a.tr` define `spec Counter` and `impl Counter` | Bind signature, body and obligations to member of `a::Counter` | Unique spec name `ACounter` |
| Root exports `JsonClient` as above (P1) | `web::JsonClient` and `web::response::json::Client` are the same type | Use the original unique public type |
| Sibling imports private `response::html::escape` (P1) | Private access error at use, pointing to the definition | Call through a public function |

For migration, replace an implicit sibling name with a selective import or qualify it with a module binding. Replace a path that worked only by its final segment with the exact defining path. Move a declaration into the file that owns its intended module, and move its paired spec with it. Rename a local alias on collision. For intended sibling-only APIs, use `pub(package)` for sibling access. Preserve existing external link names when renaming source declarations.

## Declaration index API (P0)

Compiler clients can call `TroutDb::declaration_index()` once a project or loose input set has loaded. It returns a read-only snapshot. Each record carries its defining module, declaration space and kind, owner, name, test attributes and source locations. A spec member and its implementing body can occupy the same record. `conflicts()` reports both locations for a duplicate. A conflicting declaration has no unique lookup result.

`ModuleHandle` and `Handle` address a module and a declaration within this snapshot. A consumer that already knows the module can use `find_member` without traversing the file path again. Use `ModuleId::encode` and `DeclarationId::encode` for interchange. Their respective `decode` methods validate the version and consume the entire input. Version 1 uses a tagged header, length-prefixed UTF-8 components and fixed-width little-endian lengths. Source locations, import spelling, iteration order, compiler handles and linkage names are excluded. Local package locators are relative to the workspace in which they were resolved. A loose input set has one anonymous package. Proof and object records include the encoded declaration owner and the references selected in the body.

## Import resolution API (P0)

A manifest build discovers modules from each package's entry directory. A consumer can select a public item from a dependency submodule even when the dependency's entry does not import it. Loose builds discover imports from the first input and any extra files named on the command line, using the first input’s directory as the source base. Package and toolchain modules share the same binding rules. The toolchain supplies the reserved `std` root.

`ResolvedProject::resolutions` and `TroutDb::resolutions()` expose the bindings from that load. Look up an import by its original file and local alias in `imports()`. A module binding identifies its defining file and resolved package slot. An item binding also carries the declaration and its source span. A spelling can have separate type and value bindings. For a written reference, `reference(file, span)` returns the declaration selected by the import or qualified path. For associated paths, `remaining_segments` counts the suffix resolved on that owner. Use `DeclarationTarget::declaration_id(&context)` with the snapshot's `IndexContext` to look up the original record in the declaration index.

The checker, verifier, and MIR receive the bound AST. An explicit call must match its owner's exact path. An unresolved qualifier produces a check error even if a free function has the same final name. Sibling functions require a module qualifier or a selective import. Within an implementation, a receiverless member can call another member of that implementation by name.

## Code generation and exports

The entry module owns the program's `main`. A sibling can independently declare a function called `main`. Calls to that function follow its resolved owner, even if its module is the only sibling in the build.

A public free function at the package entry keeps its native `trout_<name>` ABI. Other file modules include their package and module in the symbol. For example, `web::response::json::encode` and `web::response::html::encode` export as `pkg__web__response__json__encode` and `pkg__web__response__html__encode` on freestanding Wasm. Native symbols have an additional `trout_` prefix. Generic specializations are internal. A receiver method uses its implementing type. Receiverless functions with competing leaves use `static.<encoded-owner>.<name>` for each owner. A unique receiverless function on an entry-module owner retains its leaf export if no free function uses the name. Import aliases and declaration order do not select an export winner.

A trusted C declaration keeps its written C link name when used through a Trout module or alias. Competing declarations of a fixed C symbol and collisions with a generated contract wrapper are diagnosed before linking.
