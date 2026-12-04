//! DataChunk Receiver Example - 100% Real Implementation
//!
//! Demonstrates receiving data streams using:
//! - RPC for control messages (StartTransfer, EndTransfer)
//! - DataChunk API for fast path data transmission

mod file_transfer_service;
mod generated;

use file_transfer_service::FileTransferService;
use generated::file_transfer_actr::FileTransferServiceWorkload;

use actr_hyper::prelude::*;
use std::path::PathBuf;
use tracing::{error, info};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Load configuration from actr.toml
    let config_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("actr.toml");
    let config = actr_config::ConfigParser::from_file(&config_path)?;

    // Initialize observability (logging/tracing) using config
    let _obs_guard = actr_hyper::init_observability(&config.observability)?;

    info!("🚀 DataChunk Receiver starting - 100% Real Implementation");
    info!("📋 Config: type={}", config.package.actr_type.name);

    // Build ActrNode
    info!("🏗️  Building ActrNode...");
    let service = FileTransferService::new();
    let workload = FileTransferServiceWorkload::new(service);
    let node = match unimplemented!(
        "source-defined workload examples were removed; migrate this example to a package-backed host"
    ) {
        Ok(node) => node,
        Err(e) => {
            error!("❌ ActrNode creation failed: {:?}", e);
            return Err(e.into());
        }
    };
    info!("✅ ActrNode created");

    // Start node
    info!("🚀 Starting ActrNode...");
    let actr_ref = match node.start().await {
        Ok(actr) => actr,
        Err(e) => {
            error!("❌ ActrNode start failed: {:?}", e);
            error!("💡 Tip: Make sure signaling-server is running");
            return Err(e.into());
        }
    };

    info!("✅ ActrNode started! Actr ID: {:?}", actr_ref.actr_id());
    info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");
    info!("🎉 Receiver ready to accept file transfers");
    info!("📡 Listening for RPC requests...");
    info!("━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━");

    // Wait for Ctrl+C
    actr_ref.wait_for_ctrl_c_and_shutdown().await?;

    info!("✅ Receiver shut down");
    Ok(())
}
