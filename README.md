## pocket (universe)

`pocket` is a runtime for running sandboxed agent JavaScript and WASM in a way that is secure, performant and durable. `pocket` is ideal for running "code-mode" agentic workflows, replacing tool calls, active monitoring and other code-like workflows with smaller (100s of lines) of scripts that the agent writes and runs.

`pocket` gives the agent a unix-y, node.js-like view of the world. It has a filesystem, it has some common executables, and those tools (mostly) work the way that it was trained. If you tell it that it's writing node.js code to run on Linux, the model will find itself right at home.

## Bug Hunter

Try out the bug-hunter demo - we take pocket for a spin with a little C compiler and point dozens of agents at a codebase to look for bugs!

https://github.com/undrgrnd-labs/pocket-bugfinder

## Quick Start

```toml
[dependencies]
pocket-sandbox = { git = "https://github.com/undrgrnd-labs/pocket" }
pocket-vfs = { git = "https://github.com/undrgrnd-labs/pocket" }
pocket-wasmtime = { git = "https://github.com/undrgrnd-labs/pocket" }
pocket-abi = { git = "https://github.com/undrgrnd-labs/pocket" }
```

```rust
use pocket_abi::{Exit, Runner};
use pocket_sandbox::Sandbox;
use pocket_vfs::HostDir;
use pocket_wasmtime::WasmRunner;

fn main() -> anyhow::Result<()> {
    let sandbox = Sandbox::builder()
        .mount("/notes", HostDir::open("./notes")?)
        .build()?;

    let mut runner = WasmRunner::new(Box::new(sandbox.root()))?;
    runner.start(r#"
        const fs = await import("node:fs");
        const text = fs.readFileSync("/notes/notes.md", "utf8");
        text.split("\n").filter((line) => line.startsWith("TODO")).length;
    "#)?;

    let exit = sandbox.root().run(&mut runner)?.exited();
    println!("{exit:?}"); // Some(Done("2"))
    Ok(())
}
```

## JavaScript

`pocket` uses QuickJS (via `rquickjs`) for its JavaScript execution. It compiles it down into WASM code for an added layer of security - no native JavaScript JIT happens on your agent's host machine.

## WASM

`pocket` uses WASM (via `wasmtime`) for WASM execution. `wasmtime` writes and runs JIT'd code but by default, the agent may only run WASM executables that you'd provided to it: the bundled tools, and anything you lay out in the boot image or name with `Builder::trust_wasm`. A WASM file the agent writes and marks executable is refused before anything compiles it. The sandbox is secure and you *could* allow the agent to write and run its own WASM executables with `Builder::allow_guest_wasm`, but this is not recommended: the agent then reaches the compiler directly, and the checks on what a program exports run only after it has been compiled.

## Virtual File System

`pocket`'s view of the world is always through a virtual file system. This allows us to intercept all operations, limit them to just what the agent can see, minimize where it can write and provide atomic checkpoints.

The VFS is pluggable and you can bring your own.

## Durability

`pocket`'s agents are fully suspendable and resumable. Every operation is tagged with a durability marker, particularly whether it has no effect on the world (i.e., *read-only*), or whether it has an effect but can be performed repeatedly with the same effect (i.e., *staged*), runs without outside influence (i.e., *pure*) or has an effect that cannot roll back (i.e., *immediate*).

## Security

`pocket` is designed with the goal that agents should not be able to influence the outside world in any way not explicitly granted by the embedder. At this time we believe this to be true, with the following caveats:

### Resource Exhaustion

`pocket` prevents many cases of resource exhaustion, but a malicious agent may still be able to take excessive amounts of memory. We are working on ensuring  all resources are accounted for. It is not recommended that fully untrusted actors be allowed to allocate resources in the sandbox, but we believe that a standard, well-behaved agent is unlikely to create a resource-exhaustion event.

### Denial of Service

`pocket` allocates fuel to all tasks, but certain VFS operations may cause an agent to take up an extremely outsized share of time. We are currently working on identifying any paths where the runtime may use more of its compute time than expected.

### Dynamic Code

While `pocket` can run arbitrary wasm binaries securely - even those created dynamically inside the sandbox - it is not recommended to allow the agents to compile code if they are not fully trusted.

## License

Licensed under either of

- Apache License, Version 2.0 (LICENSE-APACHE or <https://www.apache.org/licenses/LICENSE-2.0>)
- MIT license (LICENSE-MIT or <https://opensource.org/licenses/MIT>)

at your option.

### Contribution

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in the work by you, as defined in the Apache-2.0 license, shall be dual licensed as above, without any additional terms or conditions.
