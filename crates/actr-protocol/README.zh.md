# actr-protocol: Actr 统一协议基础层

`actr-protocol` 是 Actr 框架的协议基础层。它定义了构成框架自身运行所需的、标准化的底层通信契约，并提供与这些协议紧密相关的、无状态的工具函数。

## 1. 角色与定位

- **核心职责**:
  1.  **协议定义**: 提供 `.proto` 文件及由其生成的 Rust 类型，涵盖身份、信令、服务发现等框架级概念。
  2.  **基础工具**: 提供对核心类型的必要扩展，如 `ActrId` 的字符串解析/格式化和 `actr://` URI 的处理。

- **清晰边界**: 本模块是纯粹的**数据定义与基础工具层**。它不包含任何高级业务逻辑、运行时实现（如调度器、异步模型）或上层应用框架的 Trait 定义。

## 2. 模块架构

`actr-protocol` 的架构清晰地反映了其职责：将 Protobuf 定义转化为 Rust 代码，并辅以少量无状态的工具模块。

```mermaid
graph TD
    subgraph "actr-protocol Crate"
        direction TB
        
        subgraph "构建输入"
            ProtoDir["proto/<br/><i>actr.proto<br/>signaling.proto<br/>webrtc.proto</i>"]
        end

        BuildRs["build.rs<br/><i>(调用 prost-build)</i>"]
        
        subgraph "代码实现 (src/)"
            Generated["generated/<br/><i>(prost 生成的 Rust 类型)</i>"]
            Utils["手写工具模块<br/><i>actr_ext.rs<br/>uri.rs<br/>error.rs</i>"]
            LibRs["lib.rs<br/><i>(统一导出)</i>"]
        end

        ProtoDir --> BuildRs
        BuildRs --> Generated
        Generated --> LibRs
        Utils --> LibRs
    end
```

## 3. 核心功能

### 3.1. 协议定义

核心协议被明确划分为三个文件，职责清晰：

- **`webrtc.proto`**: 定义与 WebRTC 标准兼容的基础协商消息 (`IceCandidate`, `SessionDescription`)。
- **`actr.proto`**: 定义框架的核心业务对象，包括身份模型 (`ActrId`, `VTN`)、服务契约 (`ServiceSpec`)、访问控制 (`AclRule`) 和核心交互（`RegisterRequest`, `DiscoveryRequest`）。
- **`signaling.proto`**: 定义所有与信令服务器交互的顶层信封 `SignalingEnvelope`，并组织不同场景下的消息流。

### 3.2. 核心工具与扩展

#### a) Actr ID 扩展 (`actr_ext.rs`)

为 `ActrId` 提供了字符串表示的互相转换能力，格式为 ActrId `<serial_hex>.<realm_id>@<domain>`（见 `actr/protocols/uri.zh.md` §5.2）。`ActrId` 只含 Realm 名与 Actr serial，Actr 类型由 Actr credential 携带。旧的 `<serial_hex>@<realm_id>/<type>` 形式会被拒绝。

```rust
use actr_protocol::ActrId;

let id = ActrId {
    realm: "k7m2q9xh@example.com".to_string(),
    serial_number: 0x2af01,
};

let id_str = id.to_string_repr();
assert_eq!(id_str, "2af01.k7m2q9xh@example.com");

let parsed_id = ActrId::from_string_repr(&id_str).unwrap();
assert_eq!(id, parsed_id);
```

#### b) URI 解析 (`uri.rs`)

`actr://` 指向 Realm 或其中的 Actr：`actr://<domain>/<realm_id>[/path]` 或 `actr://<domain>/<serial>.<realm_id>[/path]`，见 `actr/protocols/uri.zh.md`。`parse_realm_name` 校验 Realm 名 `<realm_id>@<domain>`。

```rust
use actr_protocol::uri::{ActrUri, parse_realm_name};

let uri = "actr://example.com/k7m2q9xh".parse::<ActrUri>().unwrap();
assert_eq!(uri.domain(), "example.com");
assert_eq!(uri.realm_name().as_deref(), Some("k7m2q9xh@example.com"));
assert_eq!(uri.discovery_url().as_deref(), Some("https://example.com/.well-known/actr"));

assert!(parse_realm_name("k7m2q9xh@example.com").is_ok());
```

#### c) 错误处理 (`error.rs`)

定义了与本模块职责范围一致的错误类型，如 `AidError` (ID 格式错误) 和 `ActrUriError` (URI 解析错误)。

## 4. 在生态系统中的定位

`actr-protocol` 是整个框架的基石，所有其他 Crate 都直接或间接地依赖它来获取统一的类型定义。

```mermaid
graph TD
    subgraph "上层应用与工具"
        App["用户应用"]
        CLI["actr-cli"]
    end

    subgraph "SDK (接口与实现)"
        Framework["actr-framework"]
        Runtime["actr-runtime"]
    end

    subgraph "基础库"
        Config["actr-config"]
        Version["actr-version"]
    end

    subgraph "协议层"
        Protocol["<b>actr-protocol</b><br/>(当前 Crate)"]
    end

    App --> Framework
    CLI --> Protocol & Config & Version
    Framework --> Protocol
    Runtime --> Framework & Protocol
    Config --> Protocol
    Version --> Protocol

    style Protocol fill:#ffeb3b,stroke:#f57f17,stroke-width:3px
```

## 5. 开发与构建

当 `proto` 文件发生变更时，`build.rs` 会在构建过程中自动重新生成 `src/generated/` 目录下的 Rust 代码。

```bash
# 清理并重新构建，即可重新生成所有 Protobuf 类型
cargo clean && cargo build -p actr-protocol
```
