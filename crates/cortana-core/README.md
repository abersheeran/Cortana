# cortana-core

`cortana-core` is Cortana's embeddable Rust agent kernel. It runs the model, tool, hook, and tape loop. The host supplies the model and tools, chooses where tapes are stored, and handles configuration and channels.

```rust
use std::sync::Arc;

use cortana_core::{Agent, Error, Model, RunOptions};

async fn ask(model: Arc<dyn Model>, prompt: &str) -> Result<String, Error> {
    let agent = Agent::builder(model).system_prompt("Be concise.").build();
    let tape = agent.tape("conversation");
    Ok(agent.run(&tape, prompt, RunOptions::default()).await?.text)
}
```

Tools registered with `AgentBuilder::tool` stay fixed for the agent. For tools that change between steps, such as ones that depend on the conversation's topic, register a `ToolSource` with `AgentBuilder::tool_source`. The agent asks every source once at the start of each step, after `on_step_start` and before the model call, and appends its tools after the static ones, which are in name order. A static tool wins a name collision, then the first source tool with that name. The merged table supplies the initial tool list in the model request and resolves calls for that step. Use a source or the builder to register callable tools when a model hook also edits the request. A source error stops the run with `Error::ToolSource`.

Run the [offline example](examples/scripted.rs) to see a scripted model call a closure tool and stream run events.

```sh
cargo run -p cortana-core --example scripted
```
