//! # Actr Mailbox
//!
//! This module defines the core interfaces and data structures for persistent message queues.
//!
//! ## Reliable Queue Workflow
//!
//! This interface is designed as a reliable queue to prevent message loss when a consumer
//! crashes during message processing. The workflow is as follows:
//!
//! 1.  **`dequeue()`**: The consumer retrieves a batch of messages from the queue. These messages
//!     are atomically marked as `Inflight` in the database, but are **not deleted**.
//! 2.  **Process messages**: The consumer processes these messages locally.
//! 3.  **`ack()`**: When a message has been successfully processed, the consumer calls
//!     `ack(message_id)`. This **permanently deletes** the message, marking the successful
//!     completion of the work unit.
//!
//! If the consumer crashes after `dequeue` but before `ack`, those `Inflight` messages remain
//! in the database. The SQLite backend takes exclusive database ownership and
//! restores these messages to Queued when reopened. This provides at-least-once
//! delivery for unacknowledged persisted messages, not exactly-once business
//! execution: handlers must tolerate repeated side effects after a crash.

use crate::error::{StorageError, StorageResult};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use uuid::Uuid;

/// Message priority
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MessagePriority {
    Normal,
    High,
}

/// Message record retrieved from the queue
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageRecord {
    /// Message ID
    pub id: Uuid,
    /// Sender's ActrId (Protobuf bytes)
    ///
    /// # Design notes
    /// - `from` stores raw Protobuf bytes without deserializing into ActrId struct
    /// - Avoids the decode -> ActrId -> encode round-trip
    /// - Only deserialize when actually needed
    /// - Gateway passes bytes directly, zero overhead
    /// - All messages entering the Mailbox originate from WebRTC and always have a sender
    pub from: Vec<u8>,
    /// Sender's verified `ActrType` (Protobuf bytes) as known when the message
    /// arrived; `None` when the transport did not know it. The inbound ACL is
    /// checked against this, so a message dequeued after its sender
    /// disconnected, or after a restart, is judged by the type it came with.
    pub from_type: Option<Vec<u8>>,
    /// Serialized authenticated channel generation captured with this message.
    /// `None` denotes a legacy or in-process transport, never a verified peer.
    #[serde(default)]
    pub peer_context: Option<Vec<u8>>,
    /// Message content (raw bytes, not unpacked)
    pub payload: Vec<u8>,
    /// Priority
    pub priority: MessagePriority,
    /// Creation time
    pub created_at: DateTime<Utc>,
    /// Processing status
    pub status: MessageStatus,
}

/// Message processing status
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MessageStatus {
    Queued,
    Inflight,
}

/// Mailbox statistics
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MailboxStats {
    /// Total number of messages waiting in the queue
    pub queued_messages: u64,
    /// Total number of dequeued but not yet acknowledged messages
    pub inflight_messages: u64,
    /// Queued message count by priority
    pub queued_by_priority: std::collections::HashMap<MessagePriority, u64>,
}

/// Observer notified whenever a [`Mailbox`] implementation observes a
/// change in its queue depth.
///
/// Installed on a mailbox via [`Mailbox::set_depth_observer`]. Backends
/// that cannot cheaply report depth on every enqueue may return `false`
/// from that method, in which case consumers must fall back to periodic
/// polling via [`Mailbox::status`].
///
/// The observer is called synchronously from the enqueue code path;
/// implementations should therefore keep their work short (typically a
/// bounded `try_send` into a channel). Implementations must not block
/// the enqueue path and must tolerate missed notifications.
pub trait MailboxDepthObserver: Send + Sync + 'static {
    /// Called after an enqueue completes, carrying the post-enqueue
    /// queued-message count.
    fn on_depth_change(&self, queued_messages: usize);
}

/// Mailbox interface - defines core operations for message persistence
///
/// ## Usage example: `dequeue -> process -> ack` loop
///
/// The `dequeue` method automatically retrieves the next batch of messages. Callers need not
/// worry about batch size; that detail is handled internally by the implementation.
///
/// ```rust,no_run
/// use actr_runtime_mailbox::prelude::*;
/// use std::time::Duration;
///
/// async fn message_processor(mailbox: impl Mailbox) {
///     loop {
///         // 1. Retrieve the next batch of messages from the queue
///         match mailbox.dequeue().await {
///             Ok(messages) => {
///                 if messages.is_empty() {
///                     tokio::time::sleep(Duration::from_secs(1)).await;
///                     continue;
///                 }
///
///                 // 2. Process messages one by one
///                 for msg in messages {
///                     println!("Processing message: {}", msg.id);
///                     // ... execute your business logic here ...
///
///                     // 3. After successful processing, acknowledge this message
///                     if let Err(e) = mailbox.ack(msg.id).await {
///                         eprintln!("Failed to ack message {}: {}", msg.id, e);
///                     }
///                 }
///             }
///             Err(e) => {
///                 eprintln!("Failed to dequeue messages: {}", e);
///                 tokio::time::sleep(Duration::from_secs(5)).await; // Database error, wait longer
///             }
///         }
///     }
/// }
/// ```
#[cfg_attr(not(target_arch = "wasm32"), async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait(?Send))]
pub trait Mailbox: Send + Sync {
    /// Enqueue a message.
    ///
    /// # Arguments
    /// - `from`: Sender's ActrId (Protobuf bytes, provided directly by Gateway, not unpacked)
    /// - `from_type`: Sender's verified `ActrType` (Protobuf bytes), if known
    /// - `payload`: Message content (raw bytes, not unpacked)
    /// - `priority`: Message priority
    async fn enqueue(
        &self,
        from: Vec<u8>,
        from_type: Option<Vec<u8>>,
        payload: Vec<u8>,
        priority: MessagePriority,
    ) -> StorageResult<Uuid>;

    /// Enqueue with the authenticated channel generation captured at receipt.
    /// Backends without context persistence reject verified messages rather
    /// than silently degrading them to unauthenticated mailbox entries.
    async fn enqueue_with_context(
        &self,
        from: Vec<u8>,
        from_type: Option<Vec<u8>>,
        peer_context: Option<Vec<u8>>,
        payload: Vec<u8>,
        priority: MessagePriority,
    ) -> StorageResult<Uuid> {
        if peer_context.is_some() {
            return Err(StorageError::ConfigError(
                "mailbox backend cannot persist an authenticated peer context".into(),
            ));
        }
        self.enqueue(from, from_type, payload, priority).await
    }

    /// Dequeue a batch of messages from the queue.
    ///
    /// This method automatically handles priority: as long as high-priority messages exist,
    /// they are returned first. Dequeued messages are atomically marked as `Inflight` but
    /// not deleted. You must call `ack()` after processing to permanently remove them.
    async fn dequeue(&self) -> StorageResult<Vec<MessageRecord>>;

    /// Acknowledge that a message has been successfully processed, permanently removing it from the queue.
    async fn ack(&self, message_id: Uuid) -> StorageResult<()>;

    /// Get current mailbox statistics.
    async fn status(&self) -> StorageResult<MailboxStats>;

    /// Install a [`MailboxDepthObserver`] that receives a
    /// post-enqueue queued-message count on every enqueue.
    ///
    /// Returns `true` if push-based depth notification is supported by
    /// this backend and the observer has been installed. Returns
    /// `false` when the backend cannot cheaply compute depth (e.g. a
    /// remote store where `COUNT(*)` is expensive) and the caller must
    /// fall back to polling [`Mailbox::status`]; the observer is then
    /// left uninstalled.
    ///
    /// The default implementation returns `false`, so existing mailbox
    /// backends compile without change.
    fn set_depth_observer(&self, _observer: Arc<dyn MailboxDepthObserver>) -> bool {
        false
    }
}
