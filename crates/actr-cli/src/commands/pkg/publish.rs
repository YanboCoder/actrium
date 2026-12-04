//! Publish a signed package through Loran's authenticated HTTP API.

use std::{fs::File, io, path::PathBuf, time::Duration};

use actr_pack::oci::delta::{Index, Segment};
use anyhow::{Context, Result, bail, ensure};
use clap::Args as ClapArgs;
use reqwest::{Client, RequestBuilder, header};
use serde::{Deserialize, de::DeserializeOwned};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use url::{Host, Url};

use super::{load_verifying_key, load_verifying_key_from_dev_key, resolve_key_path};
use crate::core::CommandResult;

const MAX_REPLY_BYTES: usize = 64 * 1024;
const UPLOAD_PATH: &str = "/admin/api/packages";

#[derive(ClapArgs, Debug)]
pub struct Args {
    /// Signed .actr archive to publish.
    #[arg(long, value_name = "FILE")]
    package: PathBuf,
    /// Loran Admin origin or package upload URL. Reads ACTR_ADMIN_TOKEN.
    #[arg(long, value_name = "HTTPS_URL")]
    to: Url,
    /// Publisher public key (defaults to the configured Publisher keychain).
    #[arg(long, value_name = "FILE")]
    pub(super) pubkey: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Needed {
    segments: Vec<usize>,
}

#[derive(Deserialize)]
struct Publication {
    sha256: String,
    archive_bytes: u64,
    href: String,
}

fn upload_url(mut url: Url) -> Result<Url> {
    let local = match url.host().context("package destination has no host")? {
        Host::Domain(host) => host.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    };
    ensure!(
        url.scheme() == "https" || url.scheme() == "http" && local,
        "package publication requires HTTPS outside loopback"
    );
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "package destination must be a credential-free URL without a query or fragment"
    );
    ensure!(
        matches!(url.path().trim_end_matches('/'), "" | UPLOAD_PATH),
        "package destination must be the Loran Admin origin or {UPLOAD_PATH}"
    );
    url.set_path(UPLOAD_PATH);
    Ok(url)
}

pub(super) async fn execute(args: &Args, config_keychain: Option<&str>) -> Result<CommandResult> {
    let base = upload_url(args.to.clone())?;
    let token = std::env::var("ACTR_ADMIN_TOKEN")
        .context("set ACTR_ADMIN_TOKEN to a Loran Admin session token")?;
    ensure!(!token.trim().is_empty(), "ACTR_ADMIN_TOKEN is empty");
    let public_key = if let Some(path) = &args.pubkey {
        load_verifying_key(path)?
    } else {
        let path = resolve_key_path(None, config_keychain)?;
        load_verifying_key_from_dev_key(&path)?
    };
    let path = args.package.clone();
    let (file, index) = tokio::task::spawn_blocking(move || -> Result<_> {
        let mut file = File::open(path).context("could not open package")?;
        ensure!(file.metadata()?.is_file(), "package must be a regular file");
        let index = Index::from_package(&mut file)?;
        Ok((file, index))
    })
    .await??;

    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(30 * 60));
    if base.scheme() == "http" {
        builder = builder.no_proxy();
    }
    let client = builder.build()?;
    let input = serde_json::to_vec(&index)?;
    let needed: Needed = reply(
        client
            .post(endpoint(&base, "prepare"))
            .bearer_auth(&token)
            .header(header::CONTENT_TYPE, "application/json")
            .body(input.clone()),
    )
    .await?;
    let mut seen = std::collections::BTreeSet::new();
    let mut transferred_bytes = 0;
    let mut file = tokio::fs::File::from_std(file);
    for position in needed.segments {
        ensure!(
            seen.insert(position),
            "server requested a duplicate segment"
        );
        let segment = index
            .segments
            .get(position)
            .context("server requested an unknown segment")?;
        upload_segment(&client, &base, &token, &mut file, segment).await?;
        transferred_bytes += segment.length;
    }
    let result: Publication = reply(
        client
            .post(endpoint(&base, "commit"))
            .bearer_auth(&token)
            .header("x-actr-publisher-key", hex::encode(public_key.to_bytes()))
            .header(header::CONTENT_TYPE, "application/json")
            .body(input),
    )
    .await?;
    ensure!(
        result.sha256 == index.archive_sha256 && result.archive_bytes == index.archive_size,
        "server returned a publication receipt for different bytes"
    );
    Ok(CommandResult::Success(
        serde_json::json!({
            "sha256": result.sha256,
            "archive_bytes": result.archive_bytes,
            "transferred_bytes": transferred_bytes,
            "href": result.href,
        })
        .to_string(),
    ))
}

fn endpoint(base: &Url, operation: &str) -> Url {
    let mut url = base.clone();
    url.set_path(&format!("{UPLOAD_PATH}/{operation}"));
    url
}

async fn upload_segment(
    client: &Client,
    base: &Url,
    token: &str,
    file: &mut tokio::fs::File,
    segment: &Segment,
) -> Result<()> {
    file.seek(io::SeekFrom::Start(segment.offset)).await?;
    let reader = file.try_clone().await?.take(segment.length);
    let body = futures_util::stream::try_unfold(reader, |mut reader| async move {
        if reader.limit() == 0 {
            return Ok::<_, io::Error>(None);
        }
        let mut bytes = vec![0; 64 * 1024];
        let n = reader.read(&mut bytes).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "package changed during upload",
            ));
        }
        bytes.truncate(n);
        Ok(Some((bytes, reader)))
    });
    let _: serde_json::Value = reply(
        client
            .put(endpoint(base, &format!("blobs/{}", segment.sha256)))
            .bearer_auth(token)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, segment.length)
            .body(reqwest::Body::wrap_stream(body)),
    )
    .await?;
    Ok(())
}

async fn reply<T: DeserializeOwned>(request: RequestBuilder) -> Result<T> {
    let mut response = request
        .send()
        .await
        .context("package upload request failed")?;
    let status = response.status();
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            chunk.len() <= MAX_REPLY_BYTES - bytes.len(),
            "package upload response is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        let error = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
        let message = error["error"]
            .as_str()
            .unwrap_or("unexpected server response");
        bail!("package upload failed ({status}): {message}");
    }
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
#[path = "publish_tests.rs"]
mod tests;
