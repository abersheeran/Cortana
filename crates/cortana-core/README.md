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

Run the [offline example](examples/scripted.rs) to see a scripted model call a closure tool and stream run events.

```sh
cargo run -p cortana-core --example scripted
```
