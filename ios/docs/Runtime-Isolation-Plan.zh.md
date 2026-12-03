# iOS 运行时隔离计划（新架构方案）

状态：草案 / 未实施
关联文档：`macos/docs/Renderer-Process-Pool.zh.md`（macOS 多进程方案，本计划的语义对齐对象）

## 1. 背景与目标

现行 iOS 端为单进程架构：SwiftUI 外壳 + 每个 Tab 一个 `RCTRootView`，全部 Tab
共享一个 `RCTBridge`（`ios/Actrium/App/ActriumReactNativeHost.swift`），构建配置
关闭 Fabric/Hermes，走旧 Bridge + JavaScriptCore（`ios/Podfile` 中
`RCT_NEW_ARCH_ENABLED=0`、`hermes_enabled: false`、`fabric_enabled: false`）。

由此产生的问题：

1. 崩溃域为整个 App：任一 Tab 的 JS 或原生代码崩溃即全 App 退出。
2. 所有 Tab 共用同一条 JS 线程：一个 Tab 的 JS 死循环会卡死全部 Tab。
3. 内存回收只能整 App 级（jetsam），无法按 Tab 组分档回收。

目标：在 iOS 平台零特权约束下，用「WebKit 进程 → 运行时实例 → JSI 沙箱」三级
隔离逼近 Safari 的进程架构，并与 macOS 端 fingerprint 隔离语义对齐。

非目标：不追求真正的多进程（平台不允许）；不隔离原生代码崩溃（见 §9 风险）。

## 2. 平台约束

- iOS 沙盒禁止 `fork`/`posix_spawn` 自建子进程，无 XPC Service。
- 唯一可用的系统级内容进程是 `WKWebView` 的 WebContent/Networking 进程。
- Network Extension 虽可常驻独立进程，但内存上限极低且审核风险高，不采用。
- 结论：UI 与 RN 只能活在主进程内，隔离粒度上限是「独立 JS 运行时实例」。

## 3. 总体设计：三级隔离

```
Actrium 主进程（唯一自有进程）
├── SwiftUI 外壳：标签栏、导航、窗口管理
│
├── L1  WKWebView ────────────> 系统 WebContent/Networking 进程
│        承载：第三方不可信网页
│
├── L2  RN 运行时实例池（按 fingerprint 分组）
│        实例 = 独立 JS 线程 + 独立引擎实例
│        ├── system 实例      ── 历史、书签等系统 Tab 共用
│        ├── 实例 X (fingerprint X) ── Tab X1, X2 ...
│        └── 实例 Y (fingerprint Y) ── Tab Y1 ...
│
└── L3  JSI 沙箱（KeelSandboxNative，已在依赖中）
         承载：不信任的负载逻辑，宿主 JS 经窄接口调用
```

隔离强度对照 Safari：WebContent 进程 ≈ L1（借用）；站点进程组 ≈ L2（降级为
线程/运行时级）；沙箱 ≈ L3（进程内）。

## 4. 业务不变量

1. `system.*` fingerprint 的 Tab 固定进入 system 实例。
2. 相同 fingerprint 的多个 Tab 共用同一个运行时实例，但各有独立
   `RCTRootView`。
3. 不同普通 fingerprint 使用不同实例，互不共享 JS 全局状态与模块注册表。
4. Tab 变更 fingerprint 时，挂载前必须重新核对实例归属，禁止跨身份复用视图。
5. 任一实例崩溃或被回收，不影响其他实例与外壳 UI。

（与 macOS 端不变量 1:1 对应，仅隔离边界由进程降级为运行时实例。）

## 5. 运行时实例池

### 5.1 结构改造

- 将 `ActriumReactNativeHost` 由「单 factory + 单 bridge」改为实例池：
  `fingerprint -> RuntimeInstance`，每个实例持有自己的
  `RCTReactNativeFactory`/`RCTBridge` 与 `viewCache`。
- 现有 `viewForTab(tabId:)` 改为 `viewForTab(tabId:fingerprint:)`，路由到
  对应实例；视图缓存随实例生命周期管理。

### 5.2 实例上限与回收

- 实例数按设备内存分档设上限（建议：≤4GB 设备 3 个，其余 5 个，system 实例
  不计入）。
- 无 Tab 引用的普通实例进入 LRU，优先回收最久未用者；收到内存警告时立即
  回收全部无 Tab 实例。
- 回收 = 销毁 bridge 与 JS 线程，Tab 元数据保留，下次激活时按需重建。

### 5.3 引擎选型（待 Spike 确认）

现状为旧 Bridge + JSC，Android 端为 Fabric + Hermes，两端不一致。借本次改造
评估迁移到新架构 + Hermes 的多 runtime 方案；若迁移成本过高，旧架构多
bridge 同样满足实例池语义。结论记录在 §10 开放问题。

## 6. 故障恢复

- **心跳**：每个实例的 JS 侧定时上报心跳，原生侧超时（建议 5s）判定无响应。
- **重建**：销毁无响应实例（JS 线程不可中断，采用整体废弃），按 Tab 元数据
  重建实例与各 `RCTRootView`。
- **状态快照**：复用现有 snapshot 链路（`cachedViewForTab` 只读缓存），Tab 的
  URL/滚动位置等可恢复状态由 JS 侧周期性写入原生侧持久化。
- **如实声明**：原生代码（NSException/signal）崩溃仍是进程级，本方案不覆盖。

## 7. WKWebView 边界

- 第三方不可信网页一律走 `WKWebView`，不进入 RN 运行时。
- RN 与 WKWebView 之间仅经既有 bridge message 通道通信，不共享 JS 对象。

## 8. JSI 沙箱（L3）

- 不信任的负载逻辑（ACTR/Keel Guest 类）运行在 `KeelSandboxNative` 提供的
  JSI 沙箱内，宿主只暴露窄接口。
- 沙箱不隔离资源耗尽（同进程内存/CPU），定位为「隔离作恶代码」，崩溃隔离由
  L2 实例边界兜底。

## 9. 风险

| 风险 | 说明 | 缓解 |
|---|---|---|
| 内存上涨 | 每实例一份引擎 + JS 堆，数十 MB 级 | 实例上限 + LRU + 内存警告回收；阶段 0 先测基线 |
| jetsam | 总内存仍受单进程上限约束 | 实例分档上限按设备内存定 |
| 旧架构多 bridge 兼容性 | 部分三方模块假设全局单 bridge | Spike 覆盖在用模块清单 |
| 原生崩溃不可隔离 | 进程级限制，无解 | 如实写入产品预期 |

## 10. 开放问题

1. 是否借本次改造开启 Hermes（对齐 Android），还是维持 JSC？——阶段 0 给出
   性能/包体积对比后决策。
2. 新架构（bridgeless）多 runtime 与旧架构多 bridge 的迁移成本差？——阶段 0
   Spike 输出结论。
3. 实例上限的具体分档数值——依赖阶段 0 内存基线数据。

## 11. 分阶段实施与验收

| 阶段 | 内容 | 验收标准 |
|---|---|---|
| 0 | Spike：多 bridge 共存、内存基线、Hermes 评估 | 输出数据报告，回答 §10 全部问题 |
| 1 | 实例池 + fingerprint 路由（先 system + default 两实例） | 不变量 1–4 成立；不同 fingerprint Tab 运行在不同 JS 线程（可观测） |
| 2 | watchdog + 状态快照恢复 | 单实例注入死循环，其余 Tab 与外壳不受影响，5s 内自动重建恢复 |
| 3 | 实例上限 + LRU + 内存警告回收 | 内存警告后无 Tab 实例全部回收；超限分配按 LRU 淘汰 |
| 4 | keel 沙箱接入不信任负载 | 负载逻辑全部经 JSI 沙箱，宿主无可变状态直写 |

## 12. 验证门槛

1. 打开 system app 与普通 fingerprint Tab，两者 JS 线程不同；同 fingerprint
   两个 Tab 共享实例。
2. 实例 A 注入 `while(true)`，实例 B 与外壳交互正常。
3. 连续开关 50 个 Tab，实例数不超过上限，无内存持续增长。
4. 全量现有测试通过，Tab 快照、历史、书签行为与现行版本一致。
