use anyhow::{anyhow, Context, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use url::Url;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteModpack {
    pub id: String,
    pub name: String,
    pub download_url: String,
    pub file_name: String,
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub modified: Option<String>,
    /// Папка инстанса есть на диске. Запись в конфиге могла не сохраниться
    /// (старая версия, потерянный конфиг) — такое тоже показываем установленным.
    /// Заполняется бэкендом в list_remote_modpacks, при invoke всегда false.
    #[serde(default)]
    pub instance_exists: bool,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    #[serde(default)]
    modpacks: Vec<ManifestEntry>,
}

#[derive(Debug, Deserialize)]
struct ManifestEntry {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(alias = "download_url", alias = "downloadUrl")]
    url: String,
    #[serde(default, alias = "file_name", alias = "fileName")]
    file_name: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    modified: Option<String>,
}

pub async fn fetch_modpacks(source: &str) -> Result<Vec<RemoteModpack>> {
    let source = source.trim();
    if source.is_empty() {
        return Ok(Vec::new());
    }

    if is_google_drive_folder(source) {
        return fetch_google_drive_folder(source).await;
    }

    if let Ok(path) = local_path_if_exists(source) {
        return fetch_local_directory(&path).await;
    }

    if source.to_lowercase().ends_with(".json") {
        return fetch_manifest(source).await;
    }

    // Try HTTP directory listing first, then manifest.
    match fetch_http_directory(source).await {
        Ok(list) if !list.is_empty() => Ok(list),
        Ok(_) => fetch_manifest(source).await.context(
            "Source looked like a directory but no .mrpack files were found, and it is not a valid manifest JSON",
        ),
        Err(dir_err) => fetch_manifest(source).await.map_err(|manifest_err| {
            anyhow!(
                "Failed to read source as directory ({dir_err:#}) and as manifest ({manifest_err:#})"
            )
        }),
    }
}

fn is_google_drive_folder(source: &str) -> bool {
    source.contains("drive.google.com/drive/folders/")
        || source.contains("drive.google.com/embeddedfolderview")
}

fn local_path_if_exists(source: &str) -> Result<std::path::PathBuf> {
    let p = Path::new(source);
    if p.exists() && p.is_dir() {
        return Ok(p.to_path_buf());
    }
    Err(anyhow!("not a local directory"))
}

async fn fetch_manifest(url: &str) -> Result<Vec<RemoteModpack>> {
    let client = http_client()?;
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to fetch manifest: {url}"))?
        .error_for_status()
        .with_context(|| format!("manifest request returned error: {url}"))?;
    let body = resp.text().await.context("failed to read manifest body")?;
    parse_manifest(&body, url)
}

fn parse_manifest(body: &str, base_url: &str) -> Result<Vec<RemoteModpack>> {
    // Accept { "modpacks": [...] } or [...]
    let entries: Vec<ManifestEntry> = if let Ok(file) = serde_json::from_str::<ManifestFile>(body) {
        if !file.modpacks.is_empty() || body.contains("\"modpacks\"") {
            file.modpacks
        } else {
            serde_json::from_str::<Vec<ManifestEntry>>(body)
                .context("manifest is not a recognized format")?
        }
    } else {
        serde_json::from_str::<Vec<ManifestEntry>>(body)
            .context("manifest is not a recognized format")?
    };

    let mut out = Vec::new();
    for entry in entries {
        let download_url = normalize_download_url(resolve_url(base_url, &entry.url)?);
        let file_name = entry
            .file_name
            .clone()
            .or_else(|| file_name_from_url(&download_url))
            .unwrap_or_else(|| "modpack.mrpack".to_string());
        let name = entry.name.clone().unwrap_or_else(|| prettify_name(&file_name));
        let id = entry
            .id
            .clone()
            .unwrap_or_else(|| stable_id(&file_name, &download_url));
        let mut remote = RemoteModpack {
            id,
            name,
            download_url,
            file_name,
            size: entry.size,
            modified: entry.modified,
            instance_exists: false,
        };
        if let Some(ver) = entry.version.filter(|v| !v.trim().is_empty()) {
            if !remote.name.contains(&ver) {
                remote.name = format!("{} {}", remote.name, ver);
            }
        }
        out.push(remote);
    }
    Ok(out)
}

async fn fetch_http_directory(url: &str) -> Result<Vec<RemoteModpack>> {
    let client = http_client()?;
    let resp = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to fetch directory: {url}"))?
        .error_for_status()
        .with_context(|| format!("directory request returned error: {url}"))?;
    let body = resp.text().await.context("failed to read directory body")?;

    // If it looks like JSON, let manifest parser handle it.
    let trimmed = body.trim_start();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return parse_manifest(&body, url);
    }

    let href_re = Regex::new(r#"(?i)href\s*=\s*["']([^"']+\.mrpack)["']"#)?;
    let mut seen = HashMap::new();
    for cap in href_re.captures_iter(&body) {
        let href = cap.get(1).map(|m| m.as_str()).unwrap_or_default();
        if href.is_empty() {
            continue;
        }
        let download_url = match resolve_url(url, href) {
            Ok(u) => normalize_download_url(u),
            Err(_) => continue,
        };
        let file_name = file_name_from_url(&download_url).unwrap_or_else(|| href.to_string());
        let name = prettify_name(&file_name);
        let id = stable_id(&file_name, &download_url);
        seen.entry(id.clone()).or_insert(RemoteModpack {
            id,
            name,
            download_url,
            file_name,
            size: None,
            modified: None,
            instance_exists: false,
        });
    }

    let mut list: Vec<_> = seen.into_values().collect();
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(list)
}

async fn fetch_local_directory(path: &Path) -> Result<Vec<RemoteModpack>> {
    let mut list = Vec::new();
    for entry in fs_err_read_dir(path)? {
        let entry = entry?;
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let is_mrpack = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("mrpack"))
            .unwrap_or(false);
        if !is_mrpack {
            continue;
        }
        let file_name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("modpack.mrpack")
            .to_string();
        let abs = p.canonicalize().unwrap_or(p.clone());
        let download_url = Url::from_file_path(&abs)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| abs.to_string_lossy().to_string());
        let name = prettify_name(&file_name);
        let id = stable_id(&file_name, &download_url);
        let modified = entry.metadata().ok().and_then(|m| m.modified().ok()).map(|t| {
            chrono::DateTime::<chrono::Utc>::from(t)
                .format("%Y-%m-%dT%H:%M:%SZ")
                .to_string()
        });
        let size = entry.metadata().ok().map(|m| m.len());
        list.push(RemoteModpack {
            id,
            name,
            download_url,
            file_name,
            size,
            modified,
            instance_exists: false,
        });
    }
    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    Ok(list)
}

fn fs_err_read_dir(path: &Path) -> Result<std::fs::ReadDir> {
    std::fs::read_dir(path).with_context(|| format!("failed to read directory: {}", path.display()))
}

async fn fetch_google_drive_folder(source: &str) -> Result<Vec<RemoteModpack>> {
    let folder_id = extract_drive_folder_id(source)
        .ok_or_else(|| anyhow!("Could not extract Google Drive folder ID from: {source}"))?;

    // Best-effort: try the embedded folder view page and parse file IDs.
    let url = format!("https://drive.google.com/embeddedfolderview?id={folder_id}#list");
    let client = http_client()?;
    let resp = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("failed to fetch Google Drive folder: {folder_id}"))?
        .error_for_status()
        .context("Google Drive folder request failed")?;
    let body = resp.text().await.context("failed to read Drive folder body")?;

    let mut list = Vec::new();

    // Pattern 1: links like /file/d/FILE_ID/view or https://drive.google.com/file/d/FILE_ID/
    let file_re = Regex::new(r"/file/d/([a-zA-Z0-9_-]{10,})")?;
    // Pattern 2: entries with id and name in embedded view scripts/data attributes
    let entry_re = Regex::new(r#"\["([a-zA-Z0-9_-]{10,})","([^\"]+\.mrpack)"#)?;

    let mut seen_ids = std::collections::HashSet::new();
    for cap in entry_re.captures_iter(&body) {
        let file_id = cap.get(1).map(|m| m.as_str()).unwrap_or_default().to_string();
        let file_name = cap.get(2).map(|m| m.as_str()).unwrap_or_default().to_string();
        if file_id.is_empty() || file_name.is_empty() || !seen_ids.insert(file_id.clone()) {
            continue;
        }
        let download_url = drive_direct_url(&file_id);
        let name = prettify_name(&file_name);
        let id = stable_id(&file_name, &download_url);
        list.push(RemoteModpack { id, name, download_url, file_name, size: None, modified: None, instance_exists: false });
    }

    if list.is_empty() {
        // Fallback: collect any /file/d/ID and try to pair with nearby .mrpack names
        let mut ids = Vec::new();
        for cap in file_re.captures_iter(&body) {
            let file_id = cap.get(1).map(|m| m.as_str()).unwrap_or_default().to_string();
            if !file_id.is_empty() && !seen_ids.contains(&file_id) {
                seen_ids.insert(file_id.clone());
                ids.push(file_id);
            }
        }
        // Also look for .mrpack filenames in text
        let name_re = Regex::new(r">([^<]+\.mrpack)<")?;
        let names: Vec<String> = name_re
            .captures_iter(&body)
            .filter_map(|c| c.get(1).map(|m| m.as_str().trim().to_string()))
            .collect();
        for (i, file_id) in ids.into_iter().enumerate() {
            let file_name = names.get(i).cloned().unwrap_or_else(|| format!("modpack-{i}.mrpack"));
            if !file_name.to_lowercase().ends_with(".mrpack") {
                continue;
            }
            let download_url = drive_direct_url(&file_id);
            let name = prettify_name(&file_name);
            let id = stable_id(&file_name, &download_url);
            list.push(RemoteModpack { id, name, download_url, file_name, size: None, modified: None, instance_exists: false });
        }
    }

    list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    if list.is_empty() {
        return Err(anyhow!(
            "No .mrpack files found in Google Drive folder {folder_id}. Make sure the folder is public (Anyone with the link) and contains .mrpack files. For reliable results, use a manifest JSON URL or an HTTP directory."
        ));
    }
    Ok(list)
}

fn extract_drive_folder_id(source: &str) -> Option<String> {
    let re = Regex::new(r"/folders/([a-zA-Z0-9_-]+)").ok()?;
    if let Some(cap) = re.captures(source) {
        return cap.get(1).map(|m| m.as_str().to_string());
    }
    let id_re = Regex::new(r"[a-zA-Z0-9_-]{20,}").ok()?;
    id_re.find(source).map(|m| m.as_str().to_string())
}

fn drive_direct_url(file_id: &str) -> String {
    format!("https://drive.google.com/uc?export=download&id={file_id}")
}

fn normalize_download_url(url: String) -> String {
    // Dropbox shared links: force direct download
    if url.contains("dropbox.com/") {
        if url.contains("?dl=0") {
            return url.replace("?dl=0", "?dl=1");
        }
        if !url.contains("dl=1") && !url.contains("dl=0") {
            let sep = if url.contains('?') { "&" } else { "?" };
            return format!("{url}{sep}dl=1");
        }
    }
    // Google Drive file view links -> direct download
    if let Some(id) = extract_drive_file_id(&url) {
        if url.contains("/file/d/") || url.contains("open?id=") {
            return drive_direct_url(&id);
        }
    }
    url
}

fn extract_drive_file_id(url: &str) -> Option<String> {
    let re = Regex::new(r"/file/d/([a-zA-Z0-9_-]+)").ok()?;
    if let Some(cap) = re.captures(url) {
        return cap.get(1).map(|m| m.as_str().to_string());
    }
    let re2 = Regex::new(r"[?&]id=([a-zA-Z0-9_-]+)").ok()?;
    if let Some(cap) = re2.captures(url) {
        return cap.get(1).map(|m| m.as_str().to_string());
    }
    None
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent("RaveLauncher/0.1")
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .context("failed to build HTTP client")
}

fn resolve_url(base: &str, href: &str) -> Result<String> {
    if let Ok(u) = Url::parse(href) {
        return Ok(u.to_string());
    }
    let base_url = Url::parse(base).with_context(|| format!("invalid base URL: {base}"))?;
    let joined = base_url
        .join(href)
        .with_context(|| format!("failed to resolve URL {href} against {base}"))?;
    Ok(joined.to_string())
}

fn file_name_from_url(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let name = parsed.path_segments()?.next_back()?.to_string();
    if name.is_empty() { None } else { Some(name) }
}

fn prettify_name(file_name: &str) -> String {
    let stem = file_name
        .strip_suffix(".mrpack")
        .or_else(|| file_name.strip_suffix(".MRPACK"))
        .unwrap_or(file_name);
    stem.replace(['_', '-', '.'], " ")
        .split_whitespace()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn stable_id(file_name: &str, url: &str) -> String {
    // Stable-ish id based on filename; fall back to URL hash.
    let base = if file_name.to_lowercase().ends_with(".mrpack") {
        file_name.to_lowercase()
    } else {
        url.to_lowercase()
    };
    // Simple deterministic hash (FNV-1a 64-bit) to avoid extra deps.
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in base.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}
