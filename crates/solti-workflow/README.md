# solti-workflow

`then(first, second)` composes ordinary workloads with different input,
output and error types. Each receives the same attempt context. Execution
stops on failure or observed cancellation. Nest `then` to compose more steps.
A retry repeats the whole sequence. Keep compensation in the application.

[Typed steps](src/lib.rs) · [Single-permit and cancellation tests](tests/inline.rs)
