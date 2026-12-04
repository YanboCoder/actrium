# 消息流可视化全景图

> **历史/已被取代的可视化快照**：本文保留早期双层架构图的表达方式，不再作为当前源码事实入口。当前 Fast Path 不是 DOM 本地 registry/callback；真实路径是 DOM WebRTC coordinator → `packages/actr-dom/src/fast-path-forwarder.ts` → `actr.sw.js` `fast_path_data` → `sw-host::handle_dom_fast_path` → SW runtime / stream handlers。当前事实请优先读 [架构总览](./overview.zh.md) 和 [消息 I/O 详解](./message-io-entry-exit.zh.md)。

## 一图看懂：所有消息如何在 SW 和 DOM 间穿梭

```
                             🌍 远程节点
                                  │
                   ┌──────────────┼──────────────┐
                   │              │              │
              WebSocket      WebRTC DC     WebRTC Track
                   │              │              │
═══════════════════════════════════════════════════════════════════════════════
                   │              │              │
                   ↓              │              │
        ┏━━━━━━━━━━━━━━━━━━━━━━━━┓│              │
        ┃    Service Worker      ┃│              │
        ┃    (主控 + State)      ┃│              │
        ┗━━━━━━━━━━━━━━━━━━━━━━━━┛│              │
                   │              │              │
         ┌─────────┴────────┐     │              │
         │ 消息类型判断      │     │              │
         └─────┬────────┬───┘     │              │
               │        │         │              │
           RPC/*    STREAM_*      │              │
               │        │         │              │
               │        │         │              │
    ┌──────────┘        └─────────┼──────┐      │
    │                              │      │      │
    ↓                              ↓      │      │
┌─────────────────────┐    ┌──────────────┼──────┼───────┐
│ 📬 State Path       │    │  PostMessage │      │       │
│  (慢车道，需实测)   │    │      ↓       │      │       │
│                     │    └──────────────┼──────┼───────┘
│ InboundDispatcher   │                   │      │
│        ↓            │                   │      │
│ Mailbox (IndexedDB) │                   │      │
│        ↓            │                   │      │
│ MailboxProcessor    │                   │      │
│        ↓            │                   │      │
│ Scheduler           │                   │      │
│        ↓            │                   │      │
│ Actr (WebContext)  │                   │      │
│        ↓            │                   │      │
│ Gate 发送 ───────┼───────────────────┘      │
│                     │                          │
└─────────────────────┘                          │
                                                 │
═══════════════════════════════════════════════════════════════════════════════
                                                 │
        ┏━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┓│
        ┃           DOM/Window                  ┃│
        ┃      (辅助 + Fast Path)               ┃│
        ┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛│
                                                 │
                 ┌───────────────────────────────┘
                 │
                 ↓
        ┌─────────────────┐
        │ 消息类型判断     │
        └────┬──────┬─────┘
             │      │
         STREAM_* MEDIA_RTP
             │      │
             ↓      ↓
    ┌────────────────────────────────┐
    │ ⚡ Fast Path                   │
    │   (历史图：DOM 本地回调模型)     │
    │                                │
    │  DomSystem                     │
    │    ├─ StreamHandlerRegistry    │
    │    │    stream_id → callback   │
    │    │         ↓                 │
    │    │    callback(data) 并发    │
    │    │                           │
    │    └─ MediaFrameHandlerRegistry│
    │         track_id → callback    │
    │              ↓                 │
    │         callback(rtp) 零拷贝   │
    │                                │
    └────────────────────────────────┘
                   │
                   ↓
            用户应用处理
         (视频播放/文件处理)


═══════════════════════════════════════════════════════════════════════════════
                          核心流程对比
═══════════════════════════════════════════════════════════════════════════════

流程 A: RPC 消息（State Path - 可靠慢速）
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

🌍 远程节点
   │ WebSocket (RPC_REQUEST)
   ↓
SW │ InboundDispatcher (判断类型)
   ↓
SW │ Mailbox.enqueue() → IndexedDB 💾
   ↓
SW │ MailboxProcessor.dequeue() (批量)
   ↓
SW │ Scheduler (串行化)
   ↓
SW │ Actr.handle_call(ctx) (业务逻辑)
   ↓
SW │ ctx.call() → Gate
   ↓
SW │ PeerTransport
   ↓
SW │ WebSocket.send() (RPC_RESPONSE)
   ↓
🌍 远程节点

延迟: 需当前 benchmark 确认
特点: ✅ 持久化 ✅ 有序 ✅ 可靠


流程 B: Stream 消息 via WebRTC（Fast Path - 当前路径）
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

🌍 远程节点
   │ WebRTC DataChannel (STREAM_RELIABLE)
   ↓
DOM│ WebRtcReceiver
   ↓
DOM│ FastPathForwarder.forward(stream_id, data)
   ↓
DOM│ ServiceWorkerBridge.sendToSW(type="fast_path_data")
   ↓
SW │ actr.sw.js → wasm_bindgen.handle_dom_fast_path(client_id, payload)
   ↓
SW │ runtime.handle_fast_path()
   ↓
SW │ stream handler callback(data)
   ↓
👤 用户代码处理

延迟: 本文不再声明固定数字，需以当前 e2e/benchmark 为准
特点: ⚡ 绕过 Mailbox/Scheduler ⚡ 使用 Transferable 转发 ⚠️ 不再是 DOM 本地处理


流程 C: Stream 消息 via WebSocket（跨域转发）
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

🌍 远程节点
   │ WebSocket (STREAM_RELIABLE)
   ↓
SW │ WebSocket Lane 接收
   ↓
SW │ 判断类型 = STREAM_* (无法在 SW 处理)
   ↓
SW │ PostMessage → DOM
   │ { type: "forward", stream_id, data }
   ↓
DOM│ onmessage handler
   ↓
DOM│ DomSystem.dispatch_stream()
   ↓
DOM│ callback(data)
   ↓
👤 用户代码处理

延迟: ~3-4ms (多了 PostMessage)
特点: ⚡ 快 ⚠️ 比 WebRTC 稍慢


流程 D: MediaTrack（超快速路径）
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

🌍 远程节点
   │ WebRTC MediaTrack (RTP packet)
   ↓
DOM│ PeerConnection.ontrack
   ↓
DOM│ DomSystem.dispatch_media_frame()
   ↓
DOM│ MediaFrameHandlerRegistry.dispatch()
   ↓
DOM│ callback(rtp) 🎯 零拷贝
   ↓
📺 <video>/<audio> 直接播放

延迟: < 1ms
特点: 🚀 最快 🎯 零拷贝 🎬 实时


流程 E: 控制平面（State Path 控制 Fast Path）
━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━

👤 用户调用 OpenStream
   ↓
SW │ RPC: OpenStreamRequest (走 State Path)
   ↓
SW │ Actr.handle_open_stream()
   │   - 生成 stream_id = "video_123"
   │   - 创建回调函数
   ↓
SW │ PostMessage → DOM
   │ { cmd: "register_stream", stream_id, ... }
   ↓
DOM│ DomSystem.register_stream_handler(stream_id, callback)
   │ (注册到 Registry)
   ↓
SW │ RPC Response { stream_id: "video_123" }
   ↓
👤 用户收到 stream_id

═══ 现在 Fast Path 轨道已建好 ═══

🌍 远程开始发送流数据
   │ STREAM_DATA { stream_id: "video_123", data }
   ↓
   (走流程 B 或 C，直接到 callback)

═══ 关闭流 ═══

👤 用户调用 CloseStream
   ↓
SW │ RPC: CloseStreamRequest (走 State Path)
   ↓
SW │ Actr.handle_close_stream()
   ↓
SW │ PostMessage → DOM
   │ { cmd: "unregister_stream", stream_id }
   ↓
DOM│ DomSystem.unregister_stream_handler(stream_id)
   ↓
SW │ RPC Response { ok: true }

═══════════════════════════════════════════════════════════════════════════════
                           设计精髓
═══════════════════════════════════════════════════════════════════════════════

1. 职责分离
   ├─ SW:  主控 + State Path (可靠、有序、持久化)
   └─ DOM: 辅助 + Fast Path (快速、高吞吐、实时)

2. 双路径协作
   ├─ State Path 负责"建轨道"（OpenStream/CloseStream）
   └─ Fast Path 负责"跑火车"（Stream Data）

3. 智能路由
   ├─ RPC/*     → 必走 SW State Path
   ├─ STREAM_*  → 优先 DOM Fast Path
   └─ MEDIA_RTP → 只能 DOM Fast Path

4. 零轮询设计
   └─ 全程事件驱动 (watch + notify)

5. 性能优化
   ├─ WebRTC > WebSocket (P2P 优先)
   ├─ MediaTrack 零拷贝
   └─ 批量处理 (Mailbox dequeue)

═══════════════════════════════════════════════════════════════════════════════
                           符号说明
═══════════════════════════════════════════════════════════════════════════════

🌍 = 远程节点
👤 = 用户代码
SW = Service Worker
DOM = DOM/Window
📬 = State Path (慢车道)
⚡ = Fast Path (快车道)
💾 = 持久化存储
🎯 = 零拷贝
🚀 = 最快路径
📺 = 媒体播放

RPC/*      = RPC_REQUEST, RPC_RESPONSE, RPC_ERROR
STREAM_*   = STREAM_RELIABLE, STREAM_LATENCY_FIRST
MEDIA_RTP  = WebRTC MediaTrack 的 RTP 包
