# solti-model

Shared JSON data types for agents, clients and control planes. This crate
doesn't depend on Tokio, the runtime or a transport.

```rust
use solti_model::{Request, CommandId, ResourceId, Operation, Version, Revision};

let command = CommandId::new("job-8")?;
let run = Request::run(&command, "count", 1, [1,2,3])?;
let cancel = Request::cancel(command)?;

let target = ResourceId::new("node-4")?;
let operation = Operation::new("quota")?;
let apply = Request::apply(&target, operation, Version::new(1)?, Revision::new(3)?, 8192)?;
let remove = Request::remove(target, 4)?;
```

IDs and operation names are case-sensitive and occupy 1–256 bytes, with
whitespace and controls forbidden. Command and resource IDs are distinct
Rust types and share one agent namespace. Versions and revisions start at 1.
Send exact integers outside the range `i64::MIN..=u64::MAX` as strings.

Typed constructors and identifier deserializers enforce these checks. A raw
`Request` decoded from JSON keeps its fields available for rejection of a
specific delivery. Call `validate()` before processing it. The agent performs
this validation automatically, then enforces payload limits and host policy.
`Capability.input_schema` contains the optional schema of a registered input.

Use `status.decode_output::<T>()?` to deserialize a result by reference.
A pending result gives `None`. A successful unit result gives `Some(())`.
An incompatible type returns `ModelError::Decoding`.

A failed application operation can include a public `application_code`.
Its absence leaves the generic `failure` classification intact. When creating
a status in Rust, use `Status::new`. Older readers using `deny_unknown_fields`
can reject messages and checkpoints containing the new field. Upgrade those
readers before publishing codes.
