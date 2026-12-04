# Echo Real Client App

Interactive caller application for testing Echo service using Actr framework.

## Architecture

This is a peer-side caller application that:
- Runs as an Actr node with a local forwarding workload
- Connects to signaling server
- Calls remote Echo service
- Provides interactive CLI for user input

## Directory Structure

```
echo-real-client-app/
├── src/
│   ├── generated/       # Minimal generated code
│   │   ├── echo.rs     # Protobuf message types only
│   │   └── mod.rs
│   ├── message_impl.rs  # Manual Message trait implementation
│   ├── client_workload.rs  # Actr workload (message forwarding)
│   ├── app_side.rs      # User interaction layer (CLI)
│   └── main.rs          # Client entry point
└── Cargo.toml

```

The `src/generated/` folder is re-generated via `actr gen --input=proto --output=src/generated --no-scaffold` (invoked by the workspace `shell-actr-echo/start.sh`); it is ignored in git.

## Design Principles

1. **No Packaged Service**: This app does not contain the packaged Echo service implementation
2. **Minimal Generated Code**: Only protobuf messages (EchoRequest, EchoResponse)
3. **Manual Message Trait**: Implements `Message` trait manually for type-safe RPC
4. **Two-Layer Architecture**:
   - **App Side**: User interaction (stdin/stdout)
   - **Forwarding Workload**: Actr node (message forwarding)

## Components

### 1. ClientWorkload (Actr Layer)

Runs as an Actr node, forwards messages from App to the remote Echo service peer:

```
App → call(local_id, request) → ClientWorkload
                                     ↓
                              ctx.call(remote_id, request)
                                     ↓
                                Remote Server
```

### 2. AppSide (User Interaction)

Provides interactive CLI:
- Reads user input
- Calls local ClientWorkload
- Displays responses

### 3. Message Implementation

Manually implements `Message` trait for type-safe calls:

```rust
impl Message for EchoRequest {
    type Response = EchoResponse;
    fn route_key() -> &'static str {
        "echo.EchoService.Echo"
    }
}
```

## Running

```bash
# Build
cargo build

# Run (requires signaling service and echo service running)
cargo run
```

Example session:
```
===== Echo Client App =====
Type messages to send to the remote peer (type 'quit' to exit):
> Hello
[Received reply] Echo: Hello
> World
[Received reply] Echo: World
> quit
```

## Bidirectional Communication (ShellHandle)

### New Architecture (v0.2.0+)

`ActrNode::start()` now returns **two handles** for bidirectional communication:

```rust
let (running_node, shell_handle) = node.start().await?;
```

- **RunningNode**: Shell calls Workload (existing pattern)
- **ShellHandle**: Workload calls Shell (NEW capability)

### Symmetric Communication Pattern

```text
Shell (App)              Workload (Actr)
    │                            │
    ├─── RunningNode.call() ────→│  Shell → Workload
    │                            │
    │←─── ShellHandle.recv() ────┤  Workload → Shell
    │                            │
    ├─── ShellHandle.respond() →│  Shell responds
```

### Usage Example

```rust
// Shell main loop with bidirectional handling
loop {
    tokio::select! {
        // User input → Workload
        line = stdin.read_line() => {
            let resp = running_node.call(EchoRequest { message: line }).await?;
            println!("Reply: {}", resp.reply);
        }

        // Workload → Shell requests
        Some(request) = shell_handle.recv() => {
            match request.route_key() {
                "app.ShowNotification" => {
                    let notif: Notification = request.decode()?;
                    println!("📢 {}", notif.message);
                    shell_handle.respond(&request, b"ok".to_vec().into()).await?;
                }
                _ => {}
            }
        }
    }
}
```

### Future Plans

- **RPC Method Binding**: Type-safe proto-generated handlers for Shell side
- **Media Frame Support**: Real-time media streaming to Shell

## See Also

- [echo-real-server](../echo-real-server/) - Server implementation
- [shell-echo.sh](../../shell-echo.sh) - Full integration test script
- [ShellHandle Unit Tests](../../crates/runtime/tests/shell_handle_unit_test.rs) - ShellHandle test cases
