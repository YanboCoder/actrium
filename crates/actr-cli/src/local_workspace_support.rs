use std::fs;
use std::path::Path;

use anyhow::{Result, bail};

/// Route Actr crates to a local checkout while preserving existing overrides.
pub fn align_with_workspace(workspace: &Path, manifest: &Path) -> Result<()> {
    let original = fs::read_to_string(manifest)?;
    let target: toml::Value = toml::from_str(&original)?;
    let mut additions = String::new();
    if target.get("workspace").is_none() {
        additions.push_str("\n[workspace]\n");
    }
    for name in [
        "actr",
        "actr-protocol",
        "actr-framework",
        "actr-hyper",
        "actr-runtime",
        "actr-config",
        "actr-service-compat",
        "actr-runtime-mailbox",
    ] {
        let path = workspace.join("crates").join(name);
        let value = path.to_string_lossy().replace('\\', "/");
        let current = target
            .get("patch")
            .and_then(|patch| patch.get("crates-io"))
            .and_then(|patch| patch.get(name));
        if let Some(current) = current {
            if current.get("path").and_then(toml::Value::as_str) != Some(value.as_str()) {
                bail!("conflicting patch for {name} in {}", manifest.display());
            }
            continue;
        }
        additions.push_str(&format!("\n[patch.crates-io.{name:?}]\n"));
        additions.push_str(&format!("path = {}\n", toml::Value::String(value)));
    }
    if !additions.is_empty() {
        fs::write(manifest, original + &additions)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_workspace_patches_preserve_existing_overrides() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("workspace with spaces");
        fs::create_dir(&root)?;
        let manifest = temp.path().join("Cargo.toml");
        fs::write(
            &manifest,
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n\n[workspace]\n\n[patch.crates-io]\nwebrtc = { git = \"https://example.com/webrtc\", rev = \"abc\" }\n",
        )?;
        align_with_workspace(&root, &manifest)?;
        let updated = fs::read_to_string(&manifest)?;
        let parsed: toml::Value = toml::from_str(&updated)?;
        let expected_actr_path = root
            .join("crates")
            .join("actr")
            .to_string_lossy()
            .replace('\\', "/");
        assert_eq!(
            parsed["patch"]["crates-io"]["actr"]["path"].as_str(),
            Some(expected_actr_path.as_str())
        );
        assert_eq!(
            parsed["patch"]["crates-io"]["webrtc"]["rev"].as_str(),
            Some("abc")
        );
        align_with_workspace(&root, &manifest)?;
        assert_eq!(fs::read_to_string(&manifest)?, updated);
        Ok(())
    }
}
