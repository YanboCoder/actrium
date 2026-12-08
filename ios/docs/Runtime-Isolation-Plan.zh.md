# iOS 运行时隔离计划

状态：阶段 1/4 已有实现；阶段 2/3 的本地代码与自动化用例已落地。阶段 0 的
Hermes 对比、内存基线与 50 Tab 真机压测仍未完成，真机验收状态见 §12。
最近更新：2026-12-04。
关联文档：`macos/docs/Renderer-Process-Pool.zh.md`（macOS 多进程方案，本计划的语义对齐对象）

## 1. 背景与目标

改造前的 iOS 端为单进程架构：SwiftUI 外壳 + 每个 Tab 一个 `RCTRootView`，全部 Tab
共享一个 `RCTBridge`。当前 `ActriumReactNativeHost` 已改为
`RuntimeInstancePool` 的薄 facade，不同 canonical fingerprint 可持有不同 bridge。
构建配置仍关闭 Fabric/Hermes，走旧 Bridge + JavaScriptCore（`ios/Podfile` 中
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

- 当前代码按设备内存分档设上限（≤4GB 设备 3 个，其余 5 个；`system.*` 与
  `legacy.host` 不计入，也不被内存压力回收）。该数值是临时代码默认值，仍待真实
  内存基线校准。
- 无 Tab 引用的普通实例进入 LRU，复用、绑定和失去最后一个 Tab 时刷新 LRU 时钟；
  超限分配优先回收最久未用者，收到内存警告时回收全部无 Tab 普通实例。
- 活跃实例可以暂时超过上限，回收不会因内存压力销毁仍有 Tab 的实例。
- 回收会销毁 bridge 并使 root view 缓存失效，Tab 元数据保留，下次激活时按需重建。

### 5.3 引擎选型（当前决策）

当前既成决策是继续使用旧 Bridge + JSC，在此之上实现多 bridge 实例池；没有同时
迁移 bridgeless/Hermes。这个决策不代表 Hermes 性能、包体积或内存对比已经完成，
相关 Spike 仍属于阶段 0 待办。

## 6. 故障恢复

- **心跳**：`index-system.tsx` 为每个 iOS JS runtime 启动一次 1 秒定时器，
  `RuntimeWatchdog` 按弱引用 bridge 的 `ObjectIdentifier` 上报，不使用全局 Tab ID。
- **期限**：实例创建后有 10 秒 bundle 启动宽限；首次心跳后采用“最近心跳 + 5 秒”。
  所有判定使用 monotonic uptime，GCD 调度与 `checkWatchdogs(now:)` 判定分离。
- **重建**：超时且无 Tab 的实例直接回收；仍有 Tab 的实例保留 `tabInstanceMap` 与
  `BrowserViewModel` 元数据，销毁 bridge 后按 canonical fingerprint 发布 generation。
  `SingleTabRootView` 以 `tab.id + generation` 重建，legacy host 同样响应自己的
  generation，其他 fingerprint 不重建。
- **状态快照**：URL/标题沿用既有 `updateTabInfo`；滚动偏移按 Tab、按 React `useId`
  容器键保存，JS 每 2 秒上报 dirty 快照并在正常卸载时补报。原生校验 UUID、容器 ID
  和有限数值，只在变化时复用既有防抖持久化。Keel 仅在首次挂载注入恢复偏移。
- **旧架构限制**：`RCTCxxBridge.invalidate` 的 JS 清理由 RN 异步排队，实现不等待
  卡死线程退出。旧架构无法强制终止正在执行 `while(true)` 的 JS 线程；能保证外壳
  和其他运行时实例恢复，但卡死线程占用的资源可能残留。
- **如实声明**：原生代码（NSException/signal）崩溃仍是进程级，本方案不覆盖。

## 7. WKWebView 边界

- 第三方不可信网页一律走 `WKWebView`，不进入 RN 运行时。
- RN 与 WKWebView 之间仅经既有 bridge message 通道通信，不共享 JS 对象。

## 8. JSI 沙箱（L3）

- 不信任的负载逻辑（ACTR/Keel Guest 类）运行在 `KeelSandboxNative` 提供的
  JSI 沙箱内，宿主只暴露窄接口。
- 2026-12-04 静态审计确认执行链为 `StandaloneGuestApp` → `Engine.loadBundle` →
  `TenantManagerProvider`/`DefaultProvider.native` → `__KeelTenantManager` 或
  `__JSCSandboxJSI`，最终在独立原生 `JSContext` 中执行。
- 原生 provider 缺失时链路显式 throw，由 `StandaloneGuestApp` 显示错误；不会回退到
  宿主 RN JS 直接执行。bytecode 到源码的回退仍发生在同一个沙箱 context 内。
- `packages/actrium/src/runtime-host` 未发现 `eval`、`new Function`、
  `evaluateJavaScript` 等绕过入口；iOS Worker host stub 也是显式报错而非执行 guest。
- 沙箱不隔离资源耗尽（同进程内存/CPU），定位为「隔离作恶代码」，崩溃隔离由
  L2 实例边界兜底。

## 9. 风险

| 风险 | 说明 | 缓解 |
|---|---|---|
| 内存上涨 | 每实例一份引擎 + JS 堆，数十 MB 级 | 实例上限 + LRU + 内存警告回收；阶段 0 先测基线 |
| jetsam | 总内存仍受单进程上限约束 | 实例分档上限按设备内存定 |
| 旧架构多 bridge 兼容性 | 部分三方模块假设全局单 bridge | Spike 覆盖在用模块清单 |
| 原生崩溃不可隔离 | 进程级限制，无解 | 如实写入产品预期 |

## 10. 已决事项与开放问题

1. 当前实现维持 JSC + 旧 Bridge，不在本次改造中开启 Hermes；性能/包体积对比仍未做。
2. 当前多 runtime 方案建立在旧架构多 bridge 上；bridgeless 迁移成本没有重新实测，
   不把本决策描述成新架构方案已经落地。
3. 实例上限当前暂用 3/5 分档，具体数值仍依赖真实内存基线数据。

## 11. 分阶段实施与验收

| 阶段 | 内容 | 当前状态 | 验收标准 |
|---|---|---|---|
| 0 | Spike：多 bridge 共存、内存基线、Hermes 评估 | 未完成 | 输出真实数据，校准 §10 待办 |
| 1 | 实例池 + fingerprint 路由 | 已实现 | 不变量 1–4 成立；不同 fingerprint Tab 运行在不同 JS 线程（可观测） |
| 2 | watchdog + 状态快照恢复 | 本地代码与自动化用例已落地；真机死循环恢复待验收 | 单实例注入死循环，其余 Tab 与外壳不受影响，最近心跳后约 5s 开始自动重建恢复 |
| 3 | 实例上限 + LRU + 内存警告回收 | 本地代码与自动化用例已落地；内存基线待测 | 内存警告后无 Tab 普通实例全部回收；超限分配按 LRU 淘汰 |
| 4 | keel 沙箱接入不信任负载 | 既有实现；执行链静态审计完成 | 负载逻辑全部经 JSI 沙箱，宿主无可变状态直写 |

## 12. 验证门槛

1. 打开 system app 与普通 fingerprint Tab，两者 JS 线程不同；同 fingerprint
   两个 Tab 共享实例。
2. 实例 A 注入 `while(true)`，实例 B 与外壳交互正常。
3. 连续开关 50 个 Tab，实例数不超过上限，无内存持续增长。
4. 全量现有测试通过，Tab 快照、历史、书签行为与现行版本一致。

### 本地自动化记录（2026-12-04）

以下结果只覆盖本地实现，不替代上述真机与交互式验收：

- `pnpm --dir packages/actrium test`：329 个测试通过；
  `pnpm --dir packages/actrium typecheck` 通过。
- Keel `scroll-view.test.tsx`：9 个测试通过；
  `pnpm --dir packages/keel check:types` 通过。
- `npm run bundle:ios` 及直接以 `index-system.tsx` 为入口的 Metro 打包均成功，
  覆盖新增心跳与滚动恢复代码。
- Xcode 27.0、iOS 27.0 的 iPad Pro 13-inch (M5) 模拟器：定向
  `RuntimeInstancePoolTests` 与 `RuntimeViewStateTests` 共 25 个用例通过；全量
  `ActriumTests` 47 个用例通过。
- `npm run verify:ios`：generic iOS、`CODE_SIGNING_ALLOWED=NO` 构建成功。
- 未执行：交互式死循环重建、滚动恢复与内存警告端到端验收，以及 Hermes 对比、
  Instruments 内存基线和 50 Tab 真机压测。上述 XCTest 运行期间本地 Metro/日志服务
  未启动，相关 localhost 连接失败日志不影响测试判定。
