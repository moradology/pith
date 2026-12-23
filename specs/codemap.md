# Codemap Specification

## Purpose

Extract signatures (function/struct/type declarations) from source files using tree-sitter, without implementation bodies. Private items are included unless asked otherwise.

## Types

### Language

Defined in `filter.rs`, see [filter.md](filter.md#language).

### Visibility

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Visibility {
    Public,
    #[default]
    Private,
    Crate,      // Rust pub(crate)
    Super,      // Rust pub(super)
    Restricted, // Rust pub(in path)
    Protected,  // Python _ prefix convention
}
```

Displayed as `pub`, `private`, `pub(crate)`, `pub(super)`, `pub(in path)` and `protected`.

### Location

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    pub start_line: usize,  // 1-indexed
    pub end_line: usize,    // 1-indexed, inclusive
}
```

### Implementation

```rust
pub struct Implementation {
    pub name: String,         // As written, e.g. `From<u8>` or `Drop for &Hidden`
    pub line: Option<usize>,  // Where the `impl` starts; `None` if derived
}
```

### Declaration

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Declaration {
    Function {
        name: String,
        signature: String,
        visibility: Visibility,
        location: Location,
        is_async: bool,
        is_test: bool,              // Called by a test runner
        doc: Option<String>,
    },
    Struct {
        name: String,
        header: String,
        fields: Vec<Field>,
        visibility: Visibility,
        location: Location,
        methods: Vec<Declaration>,  // impl block methods grouped here
        implements: Vec<Implementation>,  // Implemented traits (Rust)
        doc: Option<String>,
    },
    Enum {
        name: String,
        header: String,
        variants: SmallVec<[String; 6]>,
        visibility: Visibility,
        location: Location,
        methods: Vec<Declaration>,
        implements: Vec<String>,
        doc: Option<String>,
    },
    Trait {
        name: String,
        header: String,
        members: Vec<Member>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    Impl {  // An impl block that cannot be attached to a type in the same file
        name: String,
        header: String,
        methods: Vec<Declaration>,
        visibility: Visibility,
        location: Location,
    },
    TypeAlias {
        name: String,
        header: String,
        target: String,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    Const {  // Constant, static, variable or class attribute
        name: String,
        header: String,
        ty: String,  // Empty when the source does not state one
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    Interface {  // TypeScript, Go
        name: String,
        header: String,
        members: Vec<Member>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    Class {  // TypeScript, JavaScript, Python
        name: String,
        header: String,
        members: Vec<Declaration>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
    Module {  // Rust mod, TypeScript namespace
        name: String,
        header: String,
        members: Vec<Declaration>,
        visibility: Visibility,
        location: Location,
        doc: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field {
    pub name: String,  // Empty for an embedded Go field
    pub ty: String,
    pub visibility: Visibility,
    pub cfg: String,  // `#[cfg(unix)]` in Rust, or empty
    pub doc: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub signature: String,
    pub doc: Option<String>,
}
```

`header` is the declaration as written in the source, minus its body, on one line: `pub struct Foo<T: Clone>`, `export class A extends B`, `const MAX: usize = 3`. Output is rendered from it, so language-specific syntax survives without per-language renderers. For a function, it is the `signature`.

Accessors common to all variants: `name()`, `visibility()`, `is_public()`, `location()`, `header()`, `doc()` and `children()`.

### Codemap

```rust
#[derive(Debug, Clone)]
pub struct Codemap {
    pub path: PathBuf,
    pub language: Language,
    pub imports: SmallVec<[Import; 8]>,
    pub declarations: SmallVec<[Declaration; 16]>,
    pub parse_error: Option<String>,
    pub hidden: usize,  // Private declarations left out, members included
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    pub source: String,                 // Module path
    pub items: SmallVec<[String; 4]>,   // Imported items
    pub statement: String,              // As written, on one line
}
```

Token counts are not part of it; the output module counts what it renders.

## Functions

### extract_codemap

```rust
pub fn extract_codemap(
    path: &Path,
    content: &str,
    language: Language,
    options: &ExtractOptions,
) -> Codemap
```

**Preconditions:**
- `language` matches the file type

**Postconditions:**
- Returns `Codemap` with extracted declarations, in source order
- If the file does not fully parse, `parse_error` is set, `declarations` may be partial

### ExtractOptions

```rust
pub struct ExtractOptions {
    pub include_docs: bool,
    pub include_private: bool,
    pub include_tests: bool,
}
```

| Field | Type | Default | Description |
|-------|------|---------|-------------|
| `include_docs` | `bool` | `false` | Extract doc comments |
| `include_private` | `bool` | `false` | Include non-public items |
| `include_tests` | `bool` | `false` | Include Rust items that only exist under `cfg(test)` |

`ExtractOptions::with_docs()` includes docs and private items. `ExtractOptions::public_only()` is the same as the default.

Private struct fields are kept in `fields` either way, so that output can tell the reader that there are more. The `Pith` builder includes private items by default.

## Language-Specific Extraction

Examples show the text output of `--public` unless stated.

### Rust

#### Imports
```rust
use std::collections::HashMap;
use crate::utils::{foo, bar};
use std::{fs, io::{self, Read}};
```
→
```rust
[
    Import { source: "std::collections", items: ["HashMap"] },
    Import { source: "crate::utils", items: ["foo", "bar"] },
    Import { source: "std", items: ["fs", "io", "io::Read"] },
]
```

- Aliases stay in the item: `b as c`
- `extern crate alloc` is an import of `alloc` without items
- A `pub use` at file level is an import, too, which output shows as an export. Inside an inline module, it is a `TypeAlias` member

#### Functions
```rust
pub fn process<T: Display>(input: &str, config: Config) -> Result<T, Error>
where
    T: Clone,
{
    // body ignored
}
```
→ `pub fn process<T: Display>(input: &str, config: Config) -> Result<T, Error> where T: Clone`

#### Async Functions
```rust
pub async fn fetch(url: &str) -> Result<Response, Error> { }
```
→ `is_async: true`, signature includes `async`

#### Structs
```rust
pub struct Config {
    pub name: String,
    timeout: Duration,
}
```
→ `Declaration::Struct { name: "Config", header: "pub struct Config", fields: [Field { name: "name", ty: "String", visibility: Public }, Field { name: "timeout", ty: "Duration", visibility: Private }] }`

- Tuple structs keep their fields in the header: `pub struct W<T>(pub T)`
- A `union` is a `Struct`

#### Enums
```rust
pub enum Status {
    /// It runs.
    Running,
    Stopped,
    Error(String),
}
```
→ `variants: ["Running", "Stopped", "Error(String)"]`, or `"Running /* It runs. */"` with docs

#### Traits
```rust
pub trait Handler: Send {
    type Out;
    const N: usize = 3;
    fn handle(&self, req: Request) -> Response;
    fn name(&self) -> &str { "x" }
}
```
→
```
pub trait Handler: Send
  type Out
  const N: usize = 3
  fn handle(&self, req: Request) -> Response
  fn name(&self) -> &str { ... }
```
Provided methods end in `{ ... }`.

#### Type Aliases
```rust
pub type Result<T> = std::result::Result<T, Error>;
```
→ `Declaration::TypeAlias { name: "Result", header: "pub type Result<T> = std::result::Result<T, Error>", target: "std::result::Result<T, Error>" }`

#### Constants and Statics
```rust
pub const MAX_SIZE: usize = 1024;
```
→ `Declaration::Const { name: "MAX_SIZE", header: "pub const MAX_SIZE: usize = 1024", ty: "usize" }`

Initializers over 80 characters become `...`.

#### Impl Blocks
```rust
#[derive(Debug)]
pub struct Config { /* ... */ }

impl Config {
    pub fn new() -> Self { }
    fn validate(&self) -> bool { }
}
impl Clone for Config { /* ... */ }
```
→ Methods and traits grouped with the type's declaration, wherever in the file the impl is:
```rust
Declaration::Struct {
    name: "Config",
    // ...
    methods: [
        Declaration::Function { name: "new", signature: "pub fn new() -> Self", visibility: Public },
        Declaration::Function { name: "validate", signature: "fn validate(&self) -> bool", visibility: Private },
    ],
    implements: ["Debug", "Clone"],
}
```

- `implements` includes derives. `for X` is added when the impl is for a reference or for concrete arguments (`From<u8> for W<u8>`, `IntoIterator for &'a E`), and a `#[cfg(..)]` prefix when it differs from the type's
- Trait impls do not list their methods and associated types
- An impl whose header adds to the type's own (extra bounds, concrete arguments, another `#[cfg]`), or whose type is not in the file, stays a separate `Impl`:
```
impl W<u8>
  pub fn byte(&self) -> u8
impl Trait for Foreign
```

#### Modules, Macros, Extern Blocks
- An inline `mod` is a `Module`. A private one is shown if a `pub use` beside it re-exports its contents
- An `extern "C"` block is a `Module`
- `macro_rules!` is a `Function` whose signature has the matchers: `macro_rules! say { ($x:expr) => ... }`. It is public only with `#[macro_export]`
- Items generated by macro calls (`bitflags!`, `cfg_if!`) are not listed

#### Conditional Compilation
`#[cfg(..)]` is shown at the start of the header: `#[cfg(feature = "x")] pub fn gated()`. Fields and variants keep theirs, too. What exists only under `cfg(test)` is omitted, fields and variants included, unless `include_tests` is set. The same goes for files and modules that start with `#![cfg(test)]`. It is not counted in `hidden`.

#### Visibility
`pub(crate)` and `pub(in crate)` are `Crate`, `pub(super)` is `Super`, `pub(in path)` is `Restricted` and `pub(self)` is `Private`. Headers keep the modifier as written, and so do fields, except that `pub(in path)` is shortened to `pub(in ..)`.

#### Tests
`is_test` is set for functions with a test attribute, such as `#[test]`, `#[tokio::test]`, `#[rstest]` or `#[cfg_attr(not(miri), test)]`. In Python it goes by the name (`test_*`), fixtures excepted, and in Go by the signature: `func TestX(t *testing.T)`, `BenchmarkX` or `FuzzX`.

### TypeScript / TSX

#### Imports
```typescript
import { useState, useEffect as ue } from 'react';
import * as utils from './utils';
import DefaultExport, { type Foo } from './module';
import fs = require('fs');
import './side';
export * from './all';
export { local };
```
→
```rust
[
    Import { source: "react", items: ["useState", "useEffect"] },
    Import { source: "./utils", items: ["*"] },
    Import { source: "./module", items: ["default", "Foo"] },
    Import { source: "fs", items: ["default"] },
    Import { source: "./side", items: [] },
    Import { source: "./all", items: ["*"] },
    Import { source: "", items: ["local"] },
]
```

Re-exports, export lists, `export = x`, `module.exports = {...}` and `exports.x = x` are in this list as well, with an empty `source` if they name local things. Output shows them as exports.

#### Functions
```typescript
export function process(input: string): Result<Output> { }
export async function fetchData(url: string): Promise<Response> { }
```
→ Signature includes export keyword, async keyword, full type annotations. If a function has overloads, only those are listed, not the implementation.

#### Arrow Functions
```typescript
export const handler = async (req: Request): Promise<Response> => { }
```
→ `Declaration::Function { name: "handler", signature: "export const handler = async (req: Request): Promise<Response> => ..." }`

#### Interfaces
```typescript
export interface Config {
    name: string;
    timeout?: number;
}
```
→ `Declaration::Interface { name: "Config", members: ["name: string", "timeout?: number"] }`

#### Types
```typescript
export type Result<T> = { ok: true, value: T } | { ok: false, error: Error };
```
→ `Declaration::TypeAlias { name: "Result", target: "{ ok: true, value: T } | { ok: false, error: Error }" }`

Members separated only by line breaks get a `;`: `type Local = { a: string; b: number }`.

#### Variables
```typescript
export const LIMIT = 10;
export const schema = z.object({ id: z.string(), name: z.string(), /* long */ }).strict();
export const STATUSES = ['active', 'paused', /* up to 25 strings */] as const;
```
→
```
export const LIMIT = 10
export const schema = z.object({ id, name }).strict()
export const STATUSES = ['active', 'paused'] as const
```
Initializers over 80 characters become an outline: calls with `(...)`, `{...}`, `[...]`, or plain `...`. Two things survive, as they are what a reader looks for:

- The keys, up to 40, of the first object passed to a call, if more than half of its values are computed. That holds for schemas and tables (`pgTable('lines', { id, status }, ...)`) and not for options
- Lists of up to 25 string literals

`export default {}` lists its properties without bodies: `export default { name: 'x', run() }`.

#### Classes
```typescript
export class Handler extends Base implements Foo {
    private secret = 1;
    constructor(private config: Config) {}
    async handle(req: Request): Promise<Response> {}
}
```
→
```
export class Handler extends Base implements Foo
  constructor(private config: Config)
  async handle(req: Request): Promise<Response>
```
`private`, `protected` and `#` members are not public, except that `protected abstract` ones are, since a subclass has to implement them. Decorators of classes, methods and fields are dropped.

#### Namespaces and Ambient Modules
`namespace X { }` and `declare module "x" { }` are a `Module`.

#### React Components (TSX)
```tsx
export function Button({ label, onClick }: ButtonProps): JSX.Element { }
export const Card: React.FC<CardProps> = ({ children }) => { }
```
→ Extracted as regular functions

#### Visibility
- What is not exported is `Private`. `export { x }`, `export default x` and `module.exports` count as exports
- Functions and classes passed to a call whose result is exported count as well, as in `export default memo(forwardRef(Button))`
- `X.y = ...` is as visible as `X`
- Everything in a declaration file (`.d.ts`) is `Public`, unless it has an export list or `export =`
- Without private items, a constant that an exported type refers to by `typeof` is included as `Public`
- A file without imports and exports is a script, whose functions, classes, types and enums are global and so `Public`
- Members of a namespace are `Private` unless exported; those of a `declare` module or namespace are `Public`

### JavaScript / JSX

Same extractor as TypeScript, with the TSX grammar:

```javascript
const fs = require('fs');
export function process(input) { }
export class Handler { }
module.exports = { process, Handler };
```
→
```
imports: fs
module.exports = { process, Handler }
2 export function process(input)
3 export class Handler
```

The contents of UMD and IIFE wrappers are not extracted.

### Python

#### Imports
```python
from typing import List, Optional
import os, sys as s
from .utils import helper as h
from x import *
```
→
```rust
[
    Import { source: "typing", items: ["List", "Optional"] },
    Import { source: "os", items: [], statement: "import os" },
    Import { source: "sys", items: [], statement: "import sys as s" },
    Import { source: ".utils", items: ["helper as h"] },
    Import { source: "x", items: [], statement: "from x import *" },
]
```

#### Functions
```python
def process(input: str) -> Result:
    """Process the input data."""
    pass

async def fetch_data(url: str) -> Response:
    pass
```
→ Full signature with type hints, docstring extracted if `include_docs`. Functions with identical signatures in the same scope are listed once.

#### Classes
```python
class Handler(Base):
    """Handle requests."""

    def __init__(self, config: Config) -> None:
        pass

    async def handle(self, req: Request) -> Response:
        pass

    def _private_method(self) -> None:
        pass
```
→ `Declaration::Class` with methods, attributes and nested classes; `_private_method` gets `visibility: Protected`

#### Visibility
- Names with a leading `_` are not public; dunder names such as `__init__` are
- Names listed in a top-level `__all__` are public in any case. Others are not hidden by it

#### Constants
```python
MAX: int = 3
T = Literal["a rather long string", "and more of them, over 80 characters in total", "c"]
TABLE = {"a rather long key": 1, "and more of them": 2, "over 80 characters in total": 3}
```
→
```
MAX: int = 3
T = Literal["a rather long string", "and more of them, over 80 characters in total", "c"]
TABLE = ...
```
Values, parameter defaults and decorator arguments over 80 characters are shortened, keeping their head where possible, except for lists of up to 25 string literals, such as `__all__`. A constant that is assigned different values, or changed with `+=`, is listed once as `NAME = ...`.

#### Decorators
```python
@dataclass
class Config:
    name: str
    timeout: int = 30
```
→
```
1-4 @dataclass class Config
3     name: str
4     timeout: int = 30
```
Decorators open the header, and the line range starts at the first one.

#### Conditional Definitions
Functions, classes and imports in `if`, `try`, `with`, `for`, `while` and `match` blocks belong to the enclosing scope. So do variables, except those assigned in `for`, `while` and `match`, which are not listed. The body of `if __name__ == "__main__":` is not listed at all.

### Go

#### Imports
```go
import (
    "fmt"
    m "net/http"
)
```
→ `[Import { source: "fmt", items: [], statement: "\"fmt\"" }, Import { source: "net/http", items: [], statement: "m \"net/http\"" }]`

#### Functions
```go
func Process(input string) (Result, error) { }
func (h *Handler) Handle(req Request) Response { }
```
→ Include receiver in signature for methods. A method is grouped with its struct if that is in the same file and shown; otherwise it stays top level. That includes exported methods of unexported types, as callers can reach them through a returned value.

#### Structs
```go
type Config struct {
    Name    string
    Timeout time.Duration
    inner   int
    *Base
}
```
→ `type Config struct { Name string, Timeout time.Duration, *Base, .. }`

Exported (capitalized) = Public, unexported = Private. Struct tags are omitted.

#### Interfaces
```go
type Handler interface {
    Handle(req Request) Response
    Name() string
}
```
→ `Declaration::Interface { name: "Handler", header: "type Handler interface", members: [...] }`. Unexported members are listed too, as they show that the interface is sealed.

#### Types
```go
type ID int
type Name = string
```
→ `TypeAlias` for both, told apart by the header. An alias for a struct is a `Struct`: `type Result = struct { Ok bool, Value interface{} }`

#### Constants and Variables
```go
const (
    Red Color = iota
    Green
)
var A, b = f()
```
→
```
const Red Color = iota
const Green Color = 1
var A, _ = f()
```
- One `Const` per name, for `var` as well
- A spec without a value repeats the previous one, with `iota` replaced by its number
- Multi-line and long literals lose their contents (`[]string{...}`); other initializers over 80 characters become `...`
- Declarations named `_` are omitted

## Tree Traversal

Extractors walk the syntax tree and match on node kinds; they do not use tree-sitter queries. The walk covers top-level declarations and the containers listed above, not function bodies.

Parsers are cached per thread and grammar: Rust, TypeScript, TSX (also for JavaScript and JSX), Python and Go.

## Doc Comment Extraction

Only with `include_docs`. `doc` holds the whole text without comment markers; the text output shows its first paragraph. File-level docs (`//!`, module docstrings, package comments) are not extracted.

### Rust
```rust
/// This is a doc comment
/// It can span multiple lines
pub fn process() {}
```
Extract `///` and `/** */` comments before a declaration, attributes in between allowed. `//!` comments of an inline module belong to it. `#[doc = "..."]` is not read.

### TypeScript/JavaScript
```typescript
/**
 * JSDoc comment
 * @param input - The input string
 */
export function process(input: string) {}
```
Extract the `/**` comment directly above.

### Python
```python
def process():
    """
    Docstring here.

    Args:
        input: The input string
    """
    pass
```
Extract the first statement of a body if it is a string, and a string directly after a constant or attribute. Common indentation is removed.

### Go
```go
// Process handles the input.
// It returns the processed result.
func Process(input string) Result {}
```
Extract the comment block immediately preceding a declaration, or a trailing comment on the same line for fields, interface members, types, constants and variables. Directives such as `//go:noinline` are dropped. The comment above a parenthesized group is not attached to anything.

## Signature Formatting Rules

### Keep Full Signatures
- Generic parameters: `<T: Display + Clone>`
- Lifetime annotations: `<'a, 'b>`
- Where clauses: `where T: Clone + Send`
- Default values: `timeout: int = 30`

### Strip Bodies
- Functions end before their body
- Arrow functions end in `=> ...`
- Provided trait methods end in `{ ... }`

### Normalize Whitespace
- One line, where clauses included
- Each line break becomes a single space, or nothing next to a bracket
- Trailing commas of wrapped lists are dropped
- Comments are dropped, string literals are kept verbatim

## Parse Error Handling

If tree-sitter cannot parse part of a file:

1. Set `parse_error` field with error message
2. Extract what was successfully parsed (partial results)
3. Continue with other files

```rust
pub fn ok() {}
pub fn broken( { }
pub struct After { pub x: u8 }
```
→
```
## broken.rs
! syntax not understood near line 2; this codemap may be incomplete
1 pub fn ok()
2 pub fn broken(
3 pub struct After { pub x: u8 }
```

- Declarations after an unclosed bracket may be swallowed by it and missing
- For Rust, errors that stay inside a function body are not reported
- Valid syntax that a grammar does not know is reported as well, unless it is worked around. Among the workarounds are `&raw` on a variable, `unsafe extern` and `safe fn` in Rust, `import("x").Y<Z>` types in TypeScript, generic aliases (`type A[T any] = []T`) in Go, and type parameter defaults (`class A[T = int]`) and `t"..."` strings in Python
- In TypeScript, errors confined to a function body are not reported, as they hide no declaration

## Examples

### Rust Input
```rust
//! Module documentation

use std::collections::HashMap;
use anyhow::Result;

/// Configuration for the processor
#[derive(Debug, Clone)]
pub struct Config {
    pub name: String,
    pub timeout: Duration,
    cache: HashMap<String, Output>,
}

impl Config {
    /// Create a new config with defaults
    pub fn new() -> Self {
        Self { name: "default".into(), timeout: Duration::from_secs(30), cache: HashMap::new() }
    }

    fn validate(&self) -> bool {
        !self.name.is_empty()
    }
}

/// Process data according to config
///
/// Returns an error when the config is invalid.
pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output>
where
    T: Clone + Send,
{
    todo!()
}
```

### Extracted Codemap

With `include_docs` and `include_private`:

```rust
Codemap {
    path: "src/lib.rs",
    language: Rust,
    imports: [
        Import { source: "std::collections", items: ["HashMap"], statement: "use std::collections::HashMap" },
        Import { source: "anyhow", items: ["Result"], statement: "use anyhow::Result" },
    ],
    declarations: [
        Struct {
            name: "Config",
            header: "pub struct Config",
            fields: [
                Field { name: "name", ty: "String", visibility: Public, doc: None },
                Field { name: "timeout", ty: "Duration", visibility: Public, doc: None },
                Field { name: "cache", ty: "HashMap<String, Output>", visibility: Private, doc: None },
            ],
            visibility: Public,
            location: Location { start_line: 8, end_line: 12 },
            methods: [
                Function {
                    name: "new",
                    signature: "pub fn new() -> Self",
                    visibility: Public,
                    location: Location { start_line: 16, end_line: 18 },
                    is_async: false,
                    is_test: false,
                    doc: Some("Create a new config with defaults"),
                },
                Function {
                    name: "validate",
                    signature: "fn validate(&self) -> bool",
                    visibility: Private,
                    location: Location { start_line: 20, end_line: 22 },
                    is_async: false,
                    is_test: false,
                    doc: None,
                },
            ],
            implements: [
                Implementation { name: "Debug", line: None },
                Implementation { name: "Clone", line: None },
            ],
            doc: Some("Configuration for the processor"),
        },
        Function {
            name: "process",
            signature: "pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send",
            visibility: Public,
            location: Location { start_line: 28, end_line: 33 },
            is_async: true,
            is_test: false,
            doc: Some("Process data according to config\n\nReturns an error when the config is invalid."),
        },
    ],
    parse_error: None,
    hidden: 0,
}
```

### Rendered

`pith codemap src/lib.rs --include-docs`:

```
## src/lib.rs
imports: std::collections, anyhow
8-12  pub struct Config { pub name: String, pub timeout: Duration, cache: HashMap<String, Output> }
        // Configuration for the processor
        impl Debug, Clone
16-18   pub fn new() -> Self
          // Create a new config with defaults
20-22   fn validate(&self) -> bool
28-33 pub async fn process<T: Display>(config: &Config, data: T) -> Result<Output> where T: Clone + Send
        // Process data according to config
```
