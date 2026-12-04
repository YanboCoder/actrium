# Actrium 术语

本文记录应用组合与平台服务的术语。另见 [HTML 版](actrium-terminology.zh.html)。

## 整体关系

Actr Publisher 发布 Actr Package。Application Publisher 将所需的 Actr Package 组合成 Application Template。创建 Application 时，可以使用已有模板并选择所需的 Actr（Front / Service）组合，也可以直接选择该组合。直接选择的组合可以保存为模板。

Application 由一个或多个 Actr 组成，并对应一个 Realm。Actr Service Provider 提供并管理 Actr Service 实例。AFP 承载多个 Realm，并提供平台服务。

图中的边框表示逻辑归属，箭头表示发布、创建或服务关系。

```mermaid
flowchart TB
    Publisher["Actr Publisher"]
    Package["Actr Package"]
    ApplicationPublisher["Application Publisher"]

    subgraph Template["Application Template"]
        FrontPackage["Front.actr<br/>前台 UI"]
        ServicePackage["Service.actr<br/>核心业务"]
        OtherPackage["其他 .actr<br/>可选组件"]
    end

    Create["创建 Application<br/>选择 Front / Service"]
    Provider["Actr Service Provider"]

    subgraph Application["Application"]
        ServiceActr["Service Actr<br/>核心业务"]
        FrontActr["Front Actr<br/>当前 Tab"]
        OtherActrs["其他 Actr 及 Workspace"]
    end

    subgraph AFP["AFP / Actr Facility Provider"]
        PlatformServices["应用创建与管理<br/>Issuer 和 Signaling<br/>STUN / TURN<br/>Relay"]
    end

    RealmA["Realm A"]
    RealmB["Realm B"]
    RealmC["Realm C"]

    Publisher -->|发布| Package
    Package -->|组合成| Template
    ApplicationPublisher -->|创建和维护| Template
    ApplicationPublisher -->|直接选择组合| Create
    Template -->|使用已有模板| Create
    Create -.->|可保存为模板| Template
    Create -->|创建| Application
    Provider -->|提供可选服务实例| Create
    Provider -->|管理 Service Actr| Application
    Application -->|使用平台服务| AFP
    Application <-->|v1 一一对应| RealmA
    AFP -->|承载| RealmA
    AFP -->|承载| RealmB
    AFP -->|承载| RealmC
```

## 术语定义

| 术语 | 定义 |
| --- | --- |
| Actr Type / Actr 类型 | `ActrType` 由 `publisher`、`name`、`version` 三个必填字段组成，用于标识 `.actr` 包所对应的 Actr 类型及其具体发布版本。 |
| Actr Package / Actr 程序包 | 可独立分发和验证的 Actr 程序包，包含 Manifest、签名、Workload，以及相关契约和依赖信息。 |
| Actr | 通过 Actr Package 启动的一个独立运行实体。每个 Actr 拥有独立的 `ActrId`、运行状态和实例数据。同一个 Actr Package 可以启动多个 Actr。 |
| Actr Publisher / Actr 发布方 | 发布 Actr Package 的一方，使用域名标识，并维护 Actr Package 的签名密钥、版本和撤销信息。 |
| Application Template / 应用模板 | 由一个或多个 Actr Package 及相关服务选择信息组成，用于描述应用所需的程序包和服务组合。Application Publisher 可以创建和维护模板。创建 Application 时直接选择的服务组合也可以保存为模板。 |
| Application Publisher / 应用发布方 | 负责创建和维护 Application Template，并创建 Application。创建 Application 时，可以使用已有模板，也可以直接选择所需的 Actr（Front / Service）组合。 |
| Actr Service Provider / Actr 服务提供方 | 负责 Actr 服务的部署、启动和运行管理，并向应用提供可选择、可使用的 Actr 服务实例。每个 Actr Service 实例只能被一个 Application 使用。 |
| Application / 应用 | Application 由一个或多个 Actr 组成。无论基于已有 Application Template 创建，还是直接创建，都需要选择所需的 Actr（Front / Service）组合。直接选择的组合也可以保存为 Application Template。每个 Application 都有自己的 Realm、Service 和业务数据。 |
| Realm | Realm 是 Actrium 内部用于划分 Actr 网络中身份与信任治理边界的概念。上层业务使用 Application 表达应用。一个 Application 对应一个 Realm。 |
| Realm Member / Realm 成员 | Realm 记录加入该应用的成员及其角色。每个成员都有唯一的 `member_id`。每个 Realm 只有一位 Owner，负责管理 Realm 成员，同时拥有应用内的 Owner 角色。Editor 和 Viewer 分别是编辑者和查看者，具体应用权限由应用决定。 |
| Issuer / 身份签发 | 提供身份签发能力，为 Actr 网络中的身份和凭证提供签发服务。 |
| Signaling / 信令服务 | 提供信令服务，支持 Actr 节点之间的连接协商与信令交互。 |
| STUN / TURN / Relay / 网络服务 | 提供网络地址探测、NAT 穿透辅助、中继和数据转发等网络能力。 |
| Verifier（名称待定） | 负责 Actr 和 Application 两级授信计算的评定服务。<br><br>**`ActrAssurance`** 核验单个 Actr 上报的状态和证据，按策略计算并签发绑定当前状态摘要的授信结论。首版先交付 Actr 级权限预检。<br><br>**`ApplicationAssurance`** 基于完整、有效的应用依赖图，以及各成员当前有效的 `ActrAssurance`，按最弱项计算应用级授信。首版由 Actrium Host 汇总节点预检结果供展示，正式的应用级授信在后续阶段接入。 |
| AFP / Actr Facility Provider | Actr 生态中承担平台职责的提供方或运营方，提供应用的创建与管理、Issuer、Signaling、ICE 等平台能力，并承载多个 Realm。 |
