// SPDX-License-Identifier: AGPL-3.0-or-later
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use rill_runtime_protocol::{
    ReleaseArtifactKind, SignedReleaseIndex, RUNTIME_API_VERSION, RUNTIME_ARTIFACT_ID,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap, env, fs, io::Cursor, path::PathBuf, process::Command as StdCommand,
    time::Duration,
};
use toml::Value;
use zip::ZipArchive;

const MAX_PLUGIN_BYTES: u64 = 32 * 1024 * 1024;
const MAX_INDEX_BYTES: u64 = 1024 * 1024;
const MAX_RUNTIME_BYTES: u64 = 64 * 1024 * 1024;
const RILL_ML_RELEASE_BASE: &str = "https://github.com/hello-yunshu/rill-ml/releases/download";
const RILL_ML_STABLE_INDEX_URL: &str =
    "https://github.com/hello-yunshu/rill-ml/releases/download/local-ai-stable/stable-index.json";
// Rotation overlap: old key remains trusted for historical stable indexes;
// new indexes are signed with the 002 key.
const RILL_INDEX_TRUSTED_KEYS: &[(&str, &str)] = &[
    (
        "rillml-examples-2026-001",
        "29fd1fc2f22bd7e405aec167ff0a0d8de791f011c415075d4c5f9f64fd93fc2e",
    ),
    (
        "rillml-examples-2026-002",
        "20ca447b4659b7f7fd8ae1eb3f74f4f6320c51b6c192857d6c54d921186eaf31",
    ),
];

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    Plugins {
        #[command(subcommand)]
        command: Plugins,
    },
    Plugin {
        #[arg(trailing_var_arg = true)]
        args: Vec<String>,
    },
    /// 校验 `handlers/mira-battery-handler` 的 Cargo.lock 是否与 workspace
    /// 内 path 依赖的实际版本同步。CI 用 `--locked` 构建前先跑此命令，
    /// 避免工作区版本号升级后漏同步 handler 锁文件导致下游 model-pack 失败。
    Handler {
        #[command(subcommand)]
        command: HandlerCmd,
    },
    /// 从 rill-ml releases 下载预编译 `rill-runtime` 并拷到 `src-tauri/binaries/`，
    /// 供 Tauri `externalBin` sidecar 打包使用。文件名需带 target-triple 后缀。
    DistSidecar {
        /// 下载目标，缺省为 host target。
        #[arg(long)]
        target: Option<String>,
        /// 固定到指定稳定版本；缺省时解析 Rill 最新签名 stable index。
        #[arg(long)]
        version: Option<String>,
        /// 保留兼容性参数（预编译二进制始终为 release）。
        #[arg(long, default_value_t = true)]
        release: bool,
    },
}
#[derive(Subcommand)]
enum HandlerCmd {
    /// 对比 handler Cargo.lock 中 path 依赖的锁定版本与对应 crate Cargo.toml
    /// 声明的版本，不一致则报错。
    CheckLock,
}
#[derive(Subcommand)]
enum Plugins {
    Sync {
        #[arg(long)]
        locked: bool,
        #[arg(long)]
        offline: bool,
    },
    CheckLock {
        #[arg(long)]
        release_tag: Option<String>,
    },
    UpdateLock {
        #[arg(long)]
        release_tag: String,
        #[arg(long, default_value = "hello-yunshu/mira-mouse-plugins")]
        repository: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Lock {
    schema_version: u32,
    release_ready: bool,
    plugins: Vec<LockedPlugin>,
}
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LockedPlugin {
    plugin_id: String,
    repository: String,
    release_tag: String,
    version: String,
    asset: String,
    sha256: String,
    publisher_key_id: String,
    plugin_api: String,
    cache_path: String,
    bundle_by_default: bool,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginManifest {
    plugin_id: String,
    version: String,
    publisher_key_id: Option<String>,
    plugin_api: String,
}
struct PublishedPlugin {
    manifest: PluginManifest,
    asset: String,
    bytes: Vec<u8>,
    sha256: String,
}
#[derive(Deserialize)]
struct ReleaseResponse {
    assets: Vec<ReleaseAsset>,
}
#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

fn main() -> Result<()> {
    match Cli::parse().command {
        Command::Plugins {
            command: Plugins::Sync { locked, offline },
        } => sync(locked, offline),
        Command::Plugins {
            command: Plugins::CheckLock { release_tag },
        } => check_lock(release_tag),
        Command::Plugins {
            command:
                Plugins::UpdateLock {
                    release_tag,
                    repository,
                },
        } => update_lock(&repository, &release_tag),
        Command::Plugin { args } => {
            let status = StdCommand::new("cargo")
                .args(["run", "-p", "mira-plugin-cli", "--"])
                .args(args)
                .status()?;
            if !status.success() {
                bail!("plugin command failed");
            }
            Ok(())
        }
        Command::Handler {
            command: HandlerCmd::CheckLock,
        } => handler_check_lock(),
        Command::DistSidecar {
            target,
            version,
            release,
        } => dist_sidecar(target.as_deref(), version.as_deref(), release),
    }
}

fn sync(locked: bool, offline: bool) -> Result<()> {
    if !locked {
        bail!("plugin synchronization requires --locked");
    }
    let lock: Lock = serde_json::from_slice(&fs::read("bundled-plugins.lock.json")?)?;
    if lock.schema_version != 1 {
        bail!("unsupported lock schema");
    }
    fs::create_dir_all("src-tauri/resources/plugins")?;
    for plugin in lock.plugins.into_iter().filter(|p| p.bundle_by_default) {
        if plugin.sha256.starts_with("BLOCKED_") || plugin.cache_path.starts_with("BLOCKED_") {
            bail!("{} has unresolved release metadata", plugin.plugin_id);
        }
        let bytes = load_locked_plugin(&plugin, offline)?;
        let actual = sha256_hex(&bytes);
        if actual != plugin.sha256 {
            bail!("locked hash mismatch for {}", plugin.plugin_id);
        }
        fs::write(
            PathBuf::from("src-tauri/resources/plugins").join(plugin.asset),
            bytes,
        )?;
    }
    Ok(())
}

fn check_lock(release_tag: Option<String>) -> Result<()> {
    let lock = read_lock()?;
    let mut failures = Vec::new();
    for plugin in lock.plugins.iter().filter(|p| p.bundle_by_default) {
        if plugin.sha256.starts_with("BLOCKED_") || plugin.cache_path.starts_with("BLOCKED_") {
            failures.push(format!(
                "{} has unresolved release metadata",
                plugin.plugin_id
            ));
            continue;
        }
        let tag = release_tag.as_deref().unwrap_or(&plugin.release_tag);
        let url =
            release_asset_url_parts(&plugin.repository, tag, &format!("{}.sha256", plugin.asset));
        let remote = download_text(&url)
            .with_context(|| format!("download checksum for {}", plugin.plugin_id))?;
        let remote = remote.trim();
        if remote != plugin.sha256 {
            failures.push(format!(
                "{} {} is out of sync with {}: lock={}, remote={}",
                plugin.plugin_id, plugin.asset, tag, plugin.sha256, remote
            ));
        }
    }
    if !failures.is_empty() {
        bail!(
            "plugin lock is out of sync with published release assets:\n{}\nRun `cargo run --package xtask -- plugins update-lock --release-tag <tag>` or merge the plugin-sync PR.",
            failures.join("\n")
        );
    }
    println!("plugin lock: remote checksums match");
    Ok(())
}

fn update_lock(repository: &str, release_tag: &str) -> Result<()> {
    let mut lock = read_lock()?;
    let published = download_published_plugins(repository, release_tag)?;
    let mut updated = Vec::new();
    for plugin in published {
        let Some(entry) = lock
            .plugins
            .iter_mut()
            .find(|entry| entry.plugin_id == plugin.manifest.plugin_id)
        else {
            println!(
                "Skipping {}: not in bundled-plugins.lock.json",
                plugin.manifest.plugin_id
            );
            continue;
        };
        if !entry.bundle_by_default {
            println!("Skipping {}: bundleByDefault is false", entry.plugin_id);
            continue;
        }
        let publisher_key_id =
            plugin.manifest.publisher_key_id.clone().with_context(|| {
                format!("{} is missing publisherKeyId", plugin.manifest.plugin_id)
            })?;
        if publisher_key_id.starts_with("TEST-ONLY") {
            bail!(
                "{} uses a TEST-ONLY publisher key",
                plugin.manifest.plugin_id
            );
        }

        let resource_path = format!("src-tauri/resources/plugins/{}", plugin.asset);
        if entry.asset != plugin.asset {
            let old_path = PathBuf::from(&entry.cache_path);
            let _ = fs::remove_file(old_path);
        }
        if let Some(parent) = PathBuf::from(&resource_path).parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&resource_path, &plugin.bytes)
            .with_context(|| format!("write plugin cache {resource_path}"))?;

        entry.repository = repository.to_string();
        entry.release_tag = release_tag.to_string();
        entry.version = plugin.manifest.version.clone();
        entry.asset = plugin.asset.clone();
        entry.sha256 = plugin.sha256.clone();
        entry.publisher_key_id = publisher_key_id;
        entry.plugin_api = plugin.manifest.plugin_api.clone();
        entry.cache_path = resource_path;
        updated.push(format!("{}@{}", entry.plugin_id, entry.version));
    }

    let bundled_assets = lock
        .plugins
        .iter()
        .filter(|plugin| plugin.bundle_by_default)
        .map(|plugin| format!("resources/plugins/{}", plugin.asset))
        .collect::<Vec<_>>();
    lock.release_ready = lock
        .plugins
        .iter()
        .filter(|p| p.bundle_by_default)
        .all(|p| {
            p.sha256.len() == 64
                && p.sha256.chars().all(|c| c.is_ascii_hexdigit())
                && p.repository == repository
                && !p.publisher_key_id.starts_with("TEST-ONLY")
        });
    write_lock(&lock)?;
    write_tauri_resources(&bundled_assets)?;

    if updated.is_empty() {
        println!("plugin lock: no bundled plugins updated");
    } else {
        println!("plugin lock: updated {}", updated.join(", "));
    }
    Ok(())
}

fn load_locked_plugin(plugin: &LockedPlugin, offline: bool) -> Result<Vec<u8>> {
    let source = PathBuf::from(&plugin.cache_path);
    let cached = fs::read(&source).ok();
    if let Some(bytes) = cached {
        if sha256_hex(&bytes) == plugin.sha256 {
            return Ok(bytes);
        }
        if offline {
            bail!("locked hash mismatch for {}", plugin.plugin_id);
        }
    } else if offline {
        return fs::read(&source)
            .with_context(|| format!("read locked cache {}", source.display()));
    }

    let url = release_asset_url(plugin);
    let bytes = download_bounded(&url, MAX_PLUGIN_BYTES)?;
    if sha256_hex(&bytes) != plugin.sha256 {
        bail!("downloaded hash mismatch for {}", plugin.plugin_id);
    }
    if let Some(parent) = source.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&source, &bytes)
        .with_context(|| format!("write locked cache {}", source.display()))?;
    Ok(bytes)
}

fn release_asset_url(plugin: &LockedPlugin) -> String {
    release_asset_url_parts(&plugin.repository, &plugin.release_tag, &plugin.asset)
}

fn release_asset_url_parts(repository: &str, release_tag: &str, asset: &str) -> String {
    format!(
        "https://github.com/{}/releases/download/{}/{}",
        repository,
        encode_path_segment(release_tag),
        encode_path_segment(asset)
    )
}

fn download_bounded(url: &str, max_bytes: u64) -> Result<Vec<u8>> {
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(180))
        .user_agent("mira-xtask-release-fetch/1")
        .build()?;
    let mut last_error = None;
    for attempt in 1..=3 {
        let response = client
            .get(url)
            .send()
            .and_then(|response| response.error_for_status());
        match response {
            Ok(response) => {
                if response
                    .content_length()
                    .is_some_and(|length| length > max_bytes)
                {
                    bail!("download exceeds {max_bytes} byte limit");
                }
                match response.bytes() {
                    Ok(bytes) => {
                        if bytes.len() as u64 > max_bytes {
                            bail!("download exceeds {max_bytes} byte limit");
                        }
                        return Ok(bytes.to_vec());
                    }
                    Err(error) => last_error = Some(anyhow::Error::new(error)),
                }
            }
            Err(error) => last_error = Some(anyhow::Error::new(error)),
        }
        if attempt < 3 {
            std::thread::sleep(Duration::from_millis(500 * attempt));
        }
    }
    Err(last_error.context("download failed without an error")?)
        .with_context(|| format!("download {url} after 3 attempts"))
}

fn download_text(url: &str) -> Result<String> {
    String::from_utf8(download_bounded(url, MAX_PLUGIN_BYTES)?).context("download was not UTF-8")
}

fn read_lock() -> Result<Lock> {
    let lock: Lock = serde_json::from_slice(&fs::read("bundled-plugins.lock.json")?)?;
    if lock.schema_version != 1 {
        bail!("unsupported lock schema");
    }
    Ok(lock)
}

fn write_lock(lock: &Lock) -> Result<()> {
    fs::write(
        "bundled-plugins.lock.json",
        serde_json::to_string_pretty(lock)? + "\n",
    )?;
    Ok(())
}

fn write_tauri_resources(resources: &[String]) -> Result<()> {
    let path = "src-tauri/tauri.conf.json";
    let text = fs::read_to_string(path)?;
    let config: serde_json::Value = serde_json::from_str(&text)?;
    let existing_resources = config
        .get("bundle")
        .and_then(|bundle| bundle.get("resources"))
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str);
    let existing_resources = existing_resources.map(str::to_string).collect::<Vec<_>>();
    let merged_resources = merge_bundle_resources(resources, &existing_resources);
    let key = "    \"resources\": [";
    let start = text
        .find(key)
        .context("tauri.conf.json missing bundle resources array")?;
    let body_start = start + key.len();
    let body_end = text[body_start..]
        .find("\n    ]")
        .map(|offset| body_start + offset + "\n    ]".len())
        .context("tauri.conf.json resources array is not formatted as expected")?;

    let mut replacement = String::from(key);
    for (index, resource) in merged_resources.iter().enumerate() {
        let comma = if index + 1 == merged_resources.len() {
            ""
        } else {
            ","
        };
        replacement.push_str(&format!(
            "\n      {}{}",
            serde_json::to_string(resource)?,
            comma
        ));
    }
    replacement.push_str("\n    ]");

    let mut updated = String::new();
    updated.push_str(&text[..start]);
    updated.push_str(&replacement);
    updated.push_str(&text[body_end..]);
    fs::write(path, updated)?;
    Ok(())
}

fn merge_bundle_resources(plugin_resources: &[String], existing: &[String]) -> Vec<String> {
    let mut merged = plugin_resources.to_vec();
    for resource in existing {
        // Plugin entries are authoritative from bundled-plugins.lock.json. Preserve every
        // other packaged resource, including the signed local-AI model pack.
        if !resource.starts_with("resources/plugins/") && !merged.contains(resource) {
            merged.push(resource.clone());
        }
    }
    merged
}

fn download_published_plugins(repository: &str, release_tag: &str) -> Result<Vec<PublishedPlugin>> {
    let api = format!(
        "https://api.github.com/repos/{}/releases/tags/{}",
        repository,
        encode_path_segment(release_tag)
    );
    let release: ReleaseResponse = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(60))
        .user_agent("mira-xtask-plugin-sync/0.1")
        .build()?
        .get(&api)
        .send()
        .with_context(|| format!("download {api}"))?
        .error_for_status()
        .with_context(|| format!("download {api}"))?
        .json()
        .context("parse release metadata")?;

    let mut assets = BTreeMap::new();
    for asset in release.assets {
        assets.insert(asset.name, asset.browser_download_url);
    }

    let mut plugins = Vec::new();
    let plugin_assets = assets
        .keys()
        .filter(|name| name.ends_with(".mira-plugin"))
        .cloned()
        .collect::<Vec<_>>();
    for asset in plugin_assets {
        let checksum_asset = format!("{asset}.sha256");
        let checksum_url = assets
            .get(&checksum_asset)
            .with_context(|| format!("release is missing {checksum_asset}"))?;
        let asset_url = assets
            .get(&asset)
            .with_context(|| format!("release is missing {asset}"))?;
        let bytes = download_bounded(asset_url, MAX_PLUGIN_BYTES)
            .with_context(|| format!("download {asset}"))?;
        let expected = download_text(checksum_url)
            .with_context(|| format!("download {checksum_asset}"))?
            .trim()
            .to_string();
        let actual = sha256_hex(&bytes);
        if actual != expected {
            bail!("{asset} checksum mismatch: asset={actual}, sha256={expected}");
        }
        let manifest = extract_manifest(&bytes).with_context(|| format!("extract {asset}"))?;
        plugins.push(PublishedPlugin {
            manifest,
            asset,
            bytes,
            sha256: expected,
        });
    }
    Ok(plugins)
}

fn extract_manifest(bytes: &[u8]) -> Result<PluginManifest> {
    let cursor = Cursor::new(bytes);
    let mut archive = ZipArchive::new(cursor).context("open plugin archive")?;
    let manifest = archive
        .by_name("plugin.json")
        .context("read plugin.json from plugin archive")?;
    serde_json::from_reader(manifest).context("parse plugin.json")
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

/// 从 rill-ml GitHub Releases 下载预编译的 `rill-runtime`（已启用 WASM handler），
/// 按 Tauri sidecar 约定拷到 `src-tauri/binaries/`。Tauri `externalBin` 要求文件名形如
/// `rill-runtime-<target-triple>[.exe]`，
/// 其中 target-triple 必须与构建 Tauri 应用时使用的 `--target` 一致。
fn dist_sidecar(target: Option<&str>, version: Option<&str>, _release: bool) -> Result<()> {
    let target_triple = match target {
        Some(t) => t.to_string(),
        None => host_target_triple()?,
    };
    let is_windows = target_triple.contains("windows");
    let binary_name = if is_windows {
        format!("rill-runtime-{target_triple}.exe")
    } else {
        format!("rill-runtime-{target_triple}")
    };

    let workspace_root = workspace_root()?;
    let dest_dir = workspace_root.join("src-tauri/binaries");
    fs::create_dir_all(&dest_dir)?;

    let (target_os, target_arch, target_libc) = rill_ml_platform(&target_triple)?;
    let (runtime_version, bytes) =
        download_runtime_binary(target_os, target_arch, target_libc, version)?;
    let dest = dest_dir.join(&binary_name);
    fs::write(&dest, &bytes).with_context(|| format!("write sidecar to {}", dest.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dest, fs::Permissions::from_mode(0o755))
            .with_context(|| format!("make sidecar executable at {}", dest.display()))?;
    }
    #[cfg(target_os = "macos")]
    if target_triple.contains("apple-darwin") {
        let status = StdCommand::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(&dest)
            .status()
            .context("ad-hoc sign rill-runtime")?;
        if !status.success() {
            bail!("codesign rill-runtime failed");
        }
    }
    println!(
        "dist-sidecar: downloaded Rill {} for {} → {}",
        runtime_version,
        target_triple,
        dest.display()
    );
    Ok(())
}

/// 将 Rust target triple 映射到 rill-ml release 资产的 (os, arch, libc) 命名。
/// schema v3 的 Linux runtime 同时存在 gnu / musl，Mira 的 sidecar 走 GNU 工具链，
/// 因此对 Linux 显式返回 `Some("gnu")`；macOS / Windows 不携带 libc。
fn rill_ml_platform(
    target_triple: &str,
) -> Result<(&'static str, &'static str, Option<&'static str>)> {
    match target_triple {
        "aarch64-apple-darwin" => Ok(("macos", "aarch64", None)),
        "x86_64-unknown-linux-gnu" => Ok(("linux", "x86_64", Some("gnu"))),
        "x86_64-pc-windows-msvc" => Ok(("windows", "x86_64", None)),
        other => bail!("unsupported target triple for rill-runtime download: {other}"),
    }
}

/// 从 rill-ml releases 下载 stable-index.json 并解析为 JSON。
fn fetch_rill_ml_index(version: Option<&str>) -> Result<SignedReleaseIndex> {
    if let Some(version) = version {
        parse_stable_semver(version, "requested Rill runtime version")?;
    }
    let url = version
        .map(|version| format!("{RILL_ML_RELEASE_BASE}/v{version}/stable-index.json"))
        .unwrap_or_else(|| RILL_ML_STABLE_INDEX_URL.to_string());
    let bytes = download_bounded(&url, MAX_INDEX_BYTES)?;
    let index: SignedReleaseIndex =
        serde_json::from_slice(&bytes).context("parse rill-ml stable-index.json")?;
    verify_rill_ml_index(&index)?;
    Ok(index)
}

fn verify_rill_ml_index(index: &SignedReleaseIndex) -> Result<()> {
    index
        .payload
        .validate_shape()
        .map_err(anyhow::Error::msg)
        .context("invalid rill-ml stable-index.json")?;
    let public_key_hex = RILL_INDEX_TRUSTED_KEYS
        .iter()
        .find_map(|(key_id, public_key_hex)| {
            (*key_id == index.payload.publisher_key_id).then_some(*public_key_hex)
        })
        .ok_or_else(|| anyhow::anyhow!("rill-ml stable-index.json uses an untrusted publisher"))?;
    let public_key: [u8; 32] = hex::decode(public_key_hex)?
        .try_into()
        .map_err(|_| anyhow::anyhow!("invalid Rill index public key length"))?;
    let verifying_key = VerifyingKey::from_bytes(&public_key)?;
    let signature_bytes = hex::decode(&index.signature)
        .context("invalid rill-ml stable-index.json signature encoding")?;
    let signature = Signature::from_slice(&signature_bytes)
        .context("invalid rill-ml stable-index.json signature length")?;
    verifying_key
        .verify(&canonical_json(&index.payload)?, &signature)
        .context("rill-ml stable-index.json signature verification failed")
}

fn canonical_json<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    fn sort(value: serde_json::Value) -> serde_json::Value {
        match value {
            serde_json::Value::Object(map) => serde_json::Value::Object(
                map.into_iter()
                    .map(|(key, value)| (key, sort(value)))
                    .collect(),
            ),
            serde_json::Value::Array(items) => {
                serde_json::Value::Array(items.into_iter().map(sort).collect())
            }
            other => other,
        }
    }
    let value = serde_json::to_value(value).context("encode Rill release index")?;
    serde_json::to_vec(&sort(value)).context("canonicalize Rill release index")
}

/// 在 rill-ml stable-index.json 中查找指定平台的 runtime artifact。
struct RuntimeArtifactInfo {
    version: String,
    url: String,
    sha256: String,
    size: u64,
}

fn find_runtime_artifact(
    index: &SignedReleaseIndex,
    target_os: &str,
    target_arch: &str,
    target_libc: Option<&str>,
    requested_version: Option<&str>,
) -> Result<RuntimeArtifactInfo> {
    let runtime_versions = index
        .payload
        .artifacts
        .iter()
        .filter(|artifact| {
            artifact.kind == ReleaseArtifactKind::Runtime && artifact.id == RUNTIME_ARTIFACT_ID
        })
        .map(|artifact| artifact.version.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if runtime_versions.len() != 1 {
        bail!("rill-ml stable-index.json mixes runtime versions");
    }
    let runtime_version = *runtime_versions
        .first()
        .context("rill-ml stable-index.json has no runtime artifacts")?;
    parse_stable_semver(runtime_version, "Rill runtime version")?;
    if requested_version.is_some_and(|requested| requested != runtime_version) {
        bail!("requested Rill runtime version does not match its signed index");
    }
    for artifact in &index.payload.artifacts {
        // schema v3 的 Linux runtime 同时存在 gnu / musl；Mira 只选择与目标 libc
        // 一致的变体（Linux 恒为 gnu），失败时 fail closed 而不是误选。
        if artifact.kind == ReleaseArtifactKind::Runtime
            && artifact.id == RUNTIME_ARTIFACT_ID
            && artifact.target_os.as_deref() == Some(target_os)
            && artifact.target_arch.as_deref() == Some(target_arch)
            && artifact.target_libc.as_deref() == target_libc
        {
            let expected_prefix = format!("{RILL_ML_RELEASE_BASE}/v{runtime_version}/");
            if artifact.version != runtime_version
                || artifact.runtime_api_version != RUNTIME_API_VERSION
                || !artifact.url.starts_with(&expected_prefix)
            {
                bail!("runtime artifact contract mismatch for {target_os}-{target_arch}");
            }
            return Ok(RuntimeArtifactInfo {
                version: runtime_version.to_string(),
                url: artifact.url.clone(),
                sha256: artifact.sha256.clone(),
                size: artifact.size,
            });
        }
    }
    bail!("runtime artifact for {target_os}-{target_arch} not found in rill-ml stable-index.json");
}

fn parse_stable_semver(value: &str, label: &str) -> Result<semver::Version> {
    let version = semver::Version::parse(value).with_context(|| format!("invalid {label}"))?;
    if !version.pre.is_empty() || !version.build.is_empty() {
        bail!("{label} must be a stable semantic version");
    }
    Ok(version)
}

/// 下载指定平台的 rill-runtime 预编译二进制，并通过 stable-index.json 校验 SHA-256 和大小。
fn download_runtime_binary(
    target_os: &str,
    target_arch: &str,
    target_libc: Option<&str>,
    version: Option<&str>,
) -> Result<(String, Vec<u8>)> {
    let index = fetch_rill_ml_index(version)?;
    let artifact = find_runtime_artifact(&index, target_os, target_arch, target_libc, version)?;
    if artifact.size == 0 || artifact.size > MAX_RUNTIME_BYTES {
        bail!(
            "runtime binary size {} is invalid or exceeds the {} byte limit",
            artifact.size,
            MAX_RUNTIME_BYTES
        );
    }
    let bytes = download_bounded(&artifact.url, MAX_RUNTIME_BYTES)?;
    if bytes.len() as u64 != artifact.size {
        bail!(
            "runtime binary size mismatch: expected {}, got {}",
            artifact.size,
            bytes.len()
        );
    }
    let actual = sha256_hex(&bytes);
    if actual != artifact.sha256 {
        bail!(
            "runtime binary SHA-256 mismatch: expected {}, got {}",
            artifact.sha256,
            actual
        );
    }
    Ok((artifact.version, bytes))
}

/// 通过 `rustc -vV` 解析 host target triple。
fn host_target_triple() -> Result<String> {
    let output = StdCommand::new("rustc")
        .args(["-vV"])
        .output()
        .context("run rustc -vV")?;
    if !output.status.success() {
        bail!("rustc -vV failed");
    }
    let text = String::from_utf8(output.stdout).context("rustc -vV output")?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("host: ") {
            return Ok(rest.trim().to_string());
        }
    }
    bail!("could not parse host target triple from rustc -vV output");
}

/// 解析 xtask 自身 crate 目录（CARGO_MANIFEST_DIR）的上一层，得到 workspace 根。
/// 同时被 dist_sidecar 与 handler_check_lock 复用。
fn workspace_root() -> Result<PathBuf> {
    let manifest_dir = env::var("CARGO_MANIFEST_DIR")
        .map(PathBuf::from)
        .or_else(|_| env::current_dir())?;
    manifest_dir
        .ancestors()
        .nth(1)
        .context("xtask must be run from its own crate dir")
        .map(PathBuf::from)
}

/// 校验 `handlers/mira-battery-handler` 的 Cargo.lock 中所有 path 依赖的锁定版本
/// 是否等于对应 crate Cargo.toml 声明的版本。handler 被主 workspace exclude，
/// 拥有独立 Cargo.lock，升 workspace.package.version 后必须手动 `cargo update`
/// 同步；此命令在 CI 的 rust job 最前面跑，提前拦截漏同步。
fn handler_check_lock() -> Result<()> {
    let root = workspace_root()?;
    let handler_dir = root.join("handlers/mira-battery-handler");

    let workspace_toml =
        fs::read_to_string(root.join("Cargo.toml")).context("read workspace Cargo.toml")?;
    let workspace_version =
        parse_workspace_version(&workspace_toml).context("parse workspace.package.version")?;

    let handler_toml =
        fs::read_to_string(handler_dir.join("Cargo.toml")).context("read handler Cargo.toml")?;
    let path_deps = parse_path_dependencies(&handler_toml)?;

    let lock_text =
        fs::read_to_string(handler_dir.join("Cargo.lock")).context("read handler Cargo.lock")?;
    let locked = parse_lock_packages(&lock_text)?;
    let lock_index: BTreeMap<&str, &str> = locked
        .iter()
        .map(|(name, version)| (name.as_str(), version.as_str()))
        .collect();

    let mut failures = Vec::new();
    for (name, rel_path) in &path_deps {
        let dep_toml_path = handler_dir.join(rel_path).join("Cargo.toml");
        let dep_toml = fs::read_to_string(&dep_toml_path)
            .with_context(|| format!("read {}", dep_toml_path.display()))?;
        let expected = resolve_package_version(&dep_toml, &workspace_version)
            .with_context(|| format!("resolve version for {name}"))?;
        match lock_index.get(name.as_str()) {
            None => failures.push(format!("{name}: missing from Cargo.lock")),
            Some(actual) if *actual != expected => failures.push(format!(
                "{name}: Cargo.lock pins {actual}, but Cargo.toml declares {expected}"
            )),
            _ => {}
        }
    }

    if !failures.is_empty() {
        bail!(
            "handler Cargo.lock is out of sync with workspace crates:\n{}\n\
             Run `cargo update` in handlers/mira-battery-handler/ to sync.",
            failures.join("\n")
        );
    }
    println!(
        "handler lock: mira-battery-handler Cargo.lock is in sync with workspace v{workspace_version}"
    );
    Ok(())
}

/// 从 workspace 根 Cargo.toml 解析 `[workspace.package] version`。
fn parse_workspace_version(text: &str) -> Result<String> {
    let value: Value = toml::from_str(text).context("parse Cargo.toml")?;
    let version = value
        .get("workspace")
        .and_then(|w| w.get("package"))
        .and_then(|p| p.get("version"))
        .and_then(|v| v.as_str())
        .context("workspace.package.version is missing or not a string")?;
    Ok(version.to_string())
}

/// 从 handler Cargo.toml 的 `[dependencies]`、`[dev-dependencies]`、
/// `[build-dependencies]` 中提取所有 path 依赖，返回 (crate_name, relative_path)
/// 列表。非 path 依赖（纯版本字符串、仅含 registry 来源的 table）会被跳过。
/// 同时覆盖三段是为了未来 handler 新增 dev/build path 依赖时不漏校验。
fn parse_path_dependencies(text: &str) -> Result<Vec<(String, String)>> {
    let value: Value = toml::from_str(text).context("parse Cargo.toml")?;
    let mut path_deps = Vec::new();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(deps) = value.get(section).and_then(|d| d.as_table()) else {
            continue;
        };
        for (name, spec) in deps {
            let table = match spec.as_table() {
                Some(t) => t,
                None => continue,
            };
            if let Some(path) = table.get("path").and_then(|p| p.as_str()) {
                path_deps.push((name.clone(), path.to_string()));
            }
        }
    }
    Ok(path_deps)
}

/// 从被依赖 crate 的 Cargo.toml 解析 `[package] version`。
/// 支持两种形式：`version = "0.9.6"` 或 `version.workspace = true`，
/// 后者使用 workspace_version 兜底。
fn resolve_package_version(text: &str, workspace_version: &str) -> Result<String> {
    let value: Value = toml::from_str(text).context("parse Cargo.toml")?;
    let version = value
        .get("package")
        .and_then(|p| p.get("version"))
        .context("package.version is missing")?;
    if let Some(literal) = version.as_str() {
        return Ok(literal.to_string());
    }
    let table = version
        .as_table()
        .context("package.version is neither string nor table")?;
    if table
        .get("workspace")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Ok(workspace_version.to_string());
    }
    bail!("package.version has unsupported shape: {version:?}");
}

/// 从 Cargo.lock 解析所有 `[[package]]` 的 (name, version)。
fn parse_lock_packages(text: &str) -> Result<Vec<(String, String)>> {
    #[derive(Deserialize)]
    struct LockPackage {
        name: String,
        version: String,
    }
    #[derive(Deserialize)]
    struct LockFile {
        #[serde(default)]
        package: Vec<LockPackage>,
    }
    let lock: LockFile = toml::from_str(text).context("parse Cargo.lock")?;
    Ok(lock
        .package
        .into_iter()
        .map(|p| (p.name, p.version))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::{
        merge_bundle_resources, parse_lock_packages, parse_path_dependencies,
        parse_workspace_version, resolve_package_version,
    };

    #[test]
    fn plugin_lock_updates_preserve_non_plugin_bundle_resources() {
        let merged = merge_bundle_resources(
            &["resources/plugins/new.mira-plugin".into()],
            &[
                "resources/plugins/old.mira-plugin".into(),
                "resources/local-ai/model.rillpack".into(),
                "resources/local-ai/handler.rillhandler".into(),
            ],
        );
        assert_eq!(
            merged,
            vec![
                "resources/plugins/new.mira-plugin",
                "resources/local-ai/model.rillpack",
                "resources/local-ai/handler.rillhandler"
            ]
        );
    }

    #[test]
    fn parse_workspace_version_reads_literal() {
        let text = r#"
[workspace.package]
version = "0.9.6"
edition = "2021"
"#;
        assert_eq!(parse_workspace_version(text).unwrap(), "0.9.6");
    }

    #[test]
    fn parse_workspace_version_errors_when_missing() {
        let text = r#"
[workspace]
members = ["crates/foo"]
"#;
        assert!(parse_workspace_version(text).is_err());
    }

    #[test]
    fn parse_path_dependencies_extracts_only_path_entries() {
        let text = r#"
[package]
name = "mira-battery-handler"
version = "0.8.3"

[dependencies]
mira-local-ai = { path = "../../crates/mira-local-ai" }
mira-protocol = { path = "../../crates/mira-protocol" }
serde_json = "1"
wit-bindgen = { version = "0.29" }

[dev-dependencies]
mira-testkit = { path = "../../crates/mira-testkit" }
"#;
        let deps = parse_path_dependencies(text).unwrap();
        assert_eq!(
            deps,
            vec![
                (
                    "mira-local-ai".to_string(),
                    "../../crates/mira-local-ai".to_string()
                ),
                (
                    "mira-protocol".to_string(),
                    "../../crates/mira-protocol".to_string()
                ),
                (
                    "mira-testkit".to_string(),
                    "../../crates/mira-testkit".to_string()
                ),
            ]
        );
    }

    #[test]
    fn parse_path_dependencies_returns_empty_when_no_path_deps() {
        let text = r#"
[package]
name = "foo"
version = "0.1.0"

[dependencies]
serde_json = "1"
"#;
        let deps = parse_path_dependencies(text).unwrap();
        assert!(deps.is_empty());
    }

    #[test]
    fn resolve_package_version_handles_literal() {
        let text = r#"
[package]
name = "foo"
version = "1.2.3"
"#;
        assert_eq!(resolve_package_version(text, "9.9.9").unwrap(), "1.2.3");
    }

    #[test]
    fn resolve_package_version_handles_workspace_true() {
        let text = r#"
[package]
name = "mira-local-ai"
version.workspace = true
"#;
        assert_eq!(resolve_package_version(text, "0.9.6").unwrap(), "0.9.6");
    }

    #[test]
    fn resolve_package_version_rejects_unsupported_shape() {
        let text = r#"
[package]
name = "weird"
version = { git = "https://example.com" }
"#;
        assert!(resolve_package_version(text, "0.9.6").is_err());
    }

    #[test]
    fn parse_lock_packages_indexes_by_name() {
        let text = r#"
version = 4

[[package]]
name = "mira-local-ai"
version = "0.9.6"
dependencies = ["mira-protocol"]

[[package]]
name = "serde_json"
version = "1.0.134"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;
        let packages = parse_lock_packages(text).unwrap();
        let lookup: std::collections::BTreeMap<&str, &str> = packages
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        assert_eq!(lookup.get("mira-local-ai"), Some(&"0.9.6"));
        assert_eq!(lookup.get("serde_json"), Some(&"1.0.134"));
    }

    #[test]
    fn parse_lock_packages_handles_empty_lockfile() {
        // Cargo.lock 顶层只有 version 字段、无任何 [[package]] 块时，应返回空 Vec
        // 而非反序列化失败。
        let text = r#"
version = 4
"#;
        let packages = parse_lock_packages(text).unwrap();
        assert!(packages.is_empty());
    }

    /// 端到端校验：handler 声明的 path 依赖版本与 Cargo.lock 一致时不报错，
    /// 不一致时能定位到具体 crate。此测试用内存字符串模拟整个流程，不依赖
    /// 真实文件系统。
    #[test]
    fn detect_version_mismatch_between_lock_and_toml() {
        let workspace_toml = r#"
[workspace.package]
version = "0.9.6"
"#;
        let handler_toml = r#"
[dependencies]
mira-local-ai = { path = "../../crates/mira-local-ai" }
"#;
        let dep_toml = r#"
[package]
name = "mira-local-ai"
version.workspace = true
"#;
        let lock_stale = r#"
version = 4

[[package]]
name = "mira-local-ai"
version = "0.9.0"
"#;
        let lock_fresh = r#"
version = 4

[[package]]
name = "mira-local-ai"
version = "0.9.6"
"#;

        let workspace_version = parse_workspace_version(workspace_toml).unwrap();
        let path_deps = parse_path_dependencies(handler_toml).unwrap();
        assert_eq!(path_deps.len(), 1);
        let expected = resolve_package_version(dep_toml, &workspace_version).unwrap();
        assert_eq!(expected, "0.9.6");

        // 不一致：lock=0.9.0, expected=0.9.6
        let stale = parse_lock_packages(lock_stale).unwrap();
        let stale_lookup: std::collections::BTreeMap<&str, &str> = stale
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        assert_ne!(stale_lookup.get("mira-local-ai"), Some(&expected.as_str()));

        // 一致：lock=0.9.6, expected=0.9.6
        let fresh = parse_lock_packages(lock_fresh).unwrap();
        let fresh_lookup: std::collections::BTreeMap<&str, &str> = fresh
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        assert_eq!(fresh_lookup.get("mira-local-ai"), Some(&"0.9.6"));
    }
}
