use anyhow::{anyhow, Context, Result};
use lighty_launcher::launch::Installer;
use lighty_launcher::loaders::VersionMetaData;
use lighty_launcher::prelude::*;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct LauncherManager {
    inner: Arc<Mutex<LauncherInner>>,
    /// instance name -> PID запущенного процесса игры (заполняется событием InstanceLaunched).
    pids: Arc<Mutex<HashMap<String, u32>>>,
}

#[derive(Default)]
struct LauncherInner {
    running: HashSet<String>,
    installing: HashSet<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LaunchStatus {
    pub instance: String,
    pub stage: String,
    pub message: String,
    pub progress: Option<f32>,
}

/// Снимок состояния лаунчера для восстановления UI после перезапуска.
#[derive(Debug, Clone, Serialize, Default)]
pub struct LauncherSnapshot {
    pub running: Vec<String>,
    pub installing: Vec<String>,
}

impl LauncherManager {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(LauncherInner::default())),
            pids: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn is_busy(&self, instance: &str) -> bool {
        let inner = self.inner.lock().await;
        inner.running.contains(instance) || inner.installing.contains(instance)
    }

    pub async fn snapshot(&self) -> LauncherSnapshot {
        let inner = self.inner.lock().await;
        LauncherSnapshot {
            running: inner.running.iter().cloned().collect(),
            installing: inner.installing.iter().cloned().collect(),
        }
    }

    /// Пометить/снять пометку "игра запущена". Вызывается из обработчика
    /// события Event::InstanceLaunched (и при завершении инстанса).
    pub async fn set_running(&self, instance: &str, val: bool) {
        let mut inner = self.inner.lock().await;
        if val {
            inner.running.insert(instance.to_string());
        } else {
            inner.running.remove(instance);
        }
    }

    /// Закрыть запущенную игру: SIGTERM на Unix (JVM успевает сохранить мир),
    /// taskkill /F на Windows. Пид берём из карты, заполненной событием
    /// Event::InstanceLaunched во время запуска.
    pub async fn kill_instance(&self, instance: &str) -> Result<()> {
        let pid = self
            .pids
            .lock()
            .await
            .get(instance)
            .copied()
            .ok_or_else(|| anyhow!("No running process for instance '{instance}'"))?;
        kill_pid(pid)?;
        let mut map = self.pids.lock().await;
        if map.get(instance).copied() == Some(pid) {
            map.remove(instance);
        }
        Ok(())
    }

    pub async fn launch_instance(
        &self,
        app: AppHandle,
        instance_name: String,
        nickname: String,
        mrpack_url: String,
        min_memory_mb: u32,
        max_memory_mb: u32,
    ) -> Result<()> {
        {
            let mut inner = self.inner.lock().await;
            if inner.running.contains(&instance_name) || inner.installing.contains(&instance_name) {
                return Err(anyhow!("Instance is already running or installing"));
            }
            inner.installing.insert(instance_name.clone());
        }

        let manager = self.clone();
        let app2 = app.clone();
        let instance_name_task = instance_name.clone();

        tauri::async_runtime::spawn(async move {
            let result = run_instance(
                &manager,
                &app2,
                &instance_name_task,
                &nickname,
                &mrpack_url,
                min_memory_mb,
                max_memory_mb,
            )
            .await;
            let mut inner = manager.inner.lock().await;
            inner.installing.remove(&instance_name_task);
            inner.running.remove(&instance_name_task);
            drop(inner);
            manager.pids.lock().await.remove(&instance_name_task);

            match result {
                Ok(_) => {
                    // Exit status already emitted by event handler.
                }
                Err(e) => {
                    let _ = app2.emit(
                        "launch-status",
                        LaunchStatus {
                            instance: instance_name_task,
                            stage: "error".into(),
                            message: format!("{e:#}"),
                            progress: None,
                        },
                    );
                }
            }
        });

        // Mark as running/active in UI sense; actual process state tracked by events.
        let _ = app.emit(
            "launch-status",
            LaunchStatus {
                instance: instance_name,
                stage: "starting".into(),
                message: "Preparing launch...".into(),
                progress: None,
            },
        );
        Ok(())
    }

    /// Установить сборку, не запуская игру: скачивание mrpack, установка
    /// Minecraft + модов, извлечение фона и повторная SHA1-проверка файлов.
    /// Прогресс уходит во фронтенд событиями "install-status".
    pub async fn install_pack(&self, app: AppHandle, instance_name: String, mrpack_url: String) -> Result<()> {
        {
            let mut inner = self.inner.lock().await;
            if inner.running.contains(&instance_name) {
                return Err(anyhow!("Instance is running; close the game first"));
            }
            if inner.installing.contains(&instance_name) {
                return Err(anyhow!("Install is already in progress"));
            }
            inner.installing.insert(instance_name.clone());
        }

        let manager = self.clone();
        let app2 = app.clone();
        let instance_name_task = instance_name.clone();

        emit_install_status(&app, &instance_name, "preparing", "Подготовка установки...", Some(0.0));

        tauri::async_runtime::spawn(async move {
            let result = run_install(&app2, &instance_name_task, &mrpack_url).await;
            let mut inner = manager.inner.lock().await;
            inner.installing.remove(&instance_name_task);
            drop(inner);

            match result {
                Ok(_) => emit_install_status(&app2, &instance_name_task, "done", "Установка завершена", Some(1.0)),
                Err(e) => emit_install_status(&app2, &instance_name_task, "error", format!("{e:#}"), None),
            }
        });
        Ok(())
    }
}

fn emit_status(app: &AppHandle, instance: &str, stage: &str, message: impl Into<String>, progress: Option<f32>) {
    let _ = app.emit(
        "launch-status",
        LaunchStatus {
            instance: instance.to_string(),
            stage: stage.to_string(),
            message: message.into(),
            progress,
        },
    );
}

fn emit_install_status(app: &AppHandle, instance: &str, stage: &str, message: impl Into<String>, progress: Option<f32>) {
    let _ = app.emit(
        "install-status",
        LaunchStatus {
            instance: instance.to_string(),
            stage: stage.to_string(),
            message: message.into(),
            progress,
        },
    );
}

/// SIGTERM (Unix, JVM успевает выполнить shutdown hooks и сохранить мир)
/// либо taskkill /F (Windows).
fn kill_pid(pid: u32) -> Result<()> {
    #[cfg(target_os = "windows")]
    {
        let output = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/F"])
            .output()
            .context("failed to run taskkill")?;
        if !output.status.success() {
            return Err(anyhow!(
                "taskkill failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let ret = unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) };
        if ret != 0 {
            return Err(anyhow!("kill(SIGTERM) failed for pid {pid}"));
        }
        Ok(())
    }
}

async fn run_instance(
    manager: &LauncherManager,
    app: &AppHandle,
    instance_name: &str,
    nickname: &str,
    mrpack_url: &str,
    min_memory_mb: u32,
    max_memory_mb: u32,
) -> Result<()> {
    emit_status(app, instance_name, "preparing", "Initializing...", Some(0.0));

    let event_bus = EventBus::new(2048);
    let mut receiver = event_bus.subscribe();
    let app_events = app.clone();
    let inst_events = instance_name.to_string();
    let pids_events = manager.pids.clone();
    let manager_events = manager.clone();
    let (exit_tx, exit_rx) = tokio::sync::oneshot::channel::<()>();

    // Forward lighty events to Tauri frontend
    tauri::async_runtime::spawn(async move {
        let mut exit_tx = Some(exit_tx);
        loop {
            match receiver.next().await {
                Ok(event) => {
                    let is_exit = matches!(event, Event::InstanceExited(_));
                    // Запоминаем PID запущенного процесса для кнопки ЗАКРЫТЬ
                    // и помечаем инстанс как running (для launcher_state/защиты).
                    if let Event::InstanceLaunched(launched) = &event {
                        if launched.instance_name == inst_events {
                            pids_events
                                .lock()
                                .await
                                .insert(launched.instance_name.clone(), launched.pid);
                            manager_events.set_running(&inst_events, true).await;
                        }
                    }
                    handle_lighty_event(&app_events, &inst_events, &event);
                    if is_exit {
                        pids_events.lock().await.remove(&inst_events);
                        manager_events.set_running(&inst_events, false).await;
                        if let Some(tx) = exit_tx.take() {
                            let _ = tx.send(());
                        }
                        break;
                    }
                }
                Err(_) => {
                    if let Some(tx) = exit_tx.take() {
                        let _ = tx.send(());
                    }
                    break;
                }
            }
        }
    });

    emit_status(app, instance_name, "auth", "Authenticating...", Some(0.05));

    let mut auth = OfflineAuth::new(nickname);
    let profile = auth
        .authenticate(Some(&event_bus))
        .await
        .context("Offline authentication failed")?;

    emit_status(app, instance_name, "downloading", "Downloading modpack...", Some(0.08));
    let (local_mrpack_url, _shutdown_tx, mrpack_path) = prepare_mrpack_url(mrpack_url)
        .await
        .context("Failed to prepare modpack")?;

    let mrpack_info = read_mrpack_info(&mrpack_path)
        .context("Failed to read modrinth.index.json from mrpack")?;
    emit_status(
        app,
        instance_name,
        "installing",
        format!(
            "Installing Minecraft {} ({:?} {})...",
            mrpack_info.minecraft, mrpack_info.loader, mrpack_info.loader_version
        ),
        Some(0.1),
    );

    let mut instance = VersionBuilder::new(
        instance_name,
        mrpack_info.loader.clone(),
        &mrpack_info.loader_version,
        &mrpack_info.minecraft,
    )
    .with_mod()
        .with_modrinth_modpack(local_mrpack_url)
        .done();

    emit_status(app, instance_name, "launching", "Launching Minecraft...", Some(0.9));

    // Память Java из настроек лаунчера: -Xms (минимум) и -Xmx (максимум), MiB.
    let result = instance
        .launch(&profile, JavaDistribution::Temurin)
        .with_event_bus(&event_bus)
        .with_jvm_options()
        .set("Xmx", format!("{max_memory_mb}M"))
        .set("Xms", format!("{min_memory_mb}M"))
        .done()
        .run()
        .await;

    match result {
        Ok(_) => {
            // run() returns once launch is initiated; wait for actual process exit.
            emit_status(app, instance_name, "running", "Minecraft запущен", Some(1.0));
            let _ = exit_rx.await;
            Ok(())
        }
        Err(e) => Err(anyhow!("{e:#}")),
    }
}

/// Установка без запуска. Пайплайн установки lighty сам SHA1-верифицирует
/// каждый файл (пропускает корректные, докачивает отсутствующие/битые).
/// Второй проход — явная проверка целостности.
async fn run_install(app: &AppHandle, instance_name: &str, mrpack_url: &str) -> Result<()> {
    let event_bus = EventBus::new(2048);
    let mut receiver = event_bus.subscribe();
    let app_events = app.clone();
    let inst_events = instance_name.to_string();

    tauri::async_runtime::spawn(async move {
        loop {
            match receiver.next().await {
                Ok(event) => handle_install_event(&app_events, &inst_events, &event),
                Err(_) => break,
            }
        }
    });

    emit_install_status(app, instance_name, "downloading", "Загрузка сборки...", Some(0.05));
    let (local_mrpack_url, _shutdown_tx, mrpack_path) = prepare_mrpack_url(mrpack_url)
        .await
        .context("Failed to prepare modpack")?;

    let mrpack_info = read_mrpack_info(&mrpack_path).context("Failed to read modrinth.index.json from mrpack")?;
    emit_install_status(
        app,
        instance_name,
        "installing",
        format!(
            "Установка Minecraft {} ({:?} {})...",
            mrpack_info.minecraft, mrpack_info.loader, mrpack_info.loader_version
        ),
        Some(0.1),
    );

    let mut instance = VersionBuilder::new(
        instance_name,
        mrpack_info.loader.clone(),
        &mrpack_info.loader_version,
        &mrpack_info.minecraft,
    )
    .with_mod()
        .with_modrinth_modpack(local_mrpack_url)
        .done();

    let metadata = instance
        .get_metadata()
        .await
        .map_err(|e| anyhow!("failed to resolve version metadata: {e:#}"))?;

    if let VersionMetaData::Version(v) = metadata.as_ref() {
        instance
            .install(v, Some(&event_bus))
            .await
            .map_err(|e| anyhow!("install failed: {e:#}"))?;
    } else {
        return Err(anyhow!("unexpected version metadata kind"));
    }

    // Явная проверка целостности: если всё на месте — операция no-op,
    // недостающие/повреждённые файлы будут перекачаны.
    emit_install_status(app, instance_name, "verifying", "Проверка целостности файлов (SHA1)...", Some(0.7));
    if let VersionMetaData::Version(v) = metadata.as_ref() {
        instance
            .install(v, Some(&event_bus))
            .await
            .map_err(|e| anyhow!("integrity check failed: {e:#}"))?;
    }

    // Фон сборки: prepare_mrpack_url уже извлекает background.png в кэш,
    // но на всякий случай вызываем ещё раз (идемпотентно).
    ensure_background_extracted(&mrpack_path, &simple_hash(&strip_cache_bust(mrpack_url)));

    Ok(())
}

fn handle_install_event(app: &AppHandle, instance: &str, event: &Event) {
    match event {
        Event::Modloader(me) => {
            emit_install_status(app, instance, "installing", format!("{me:?}"), None);
        }
        Event::Launch(LaunchEvent::IsInstalled { .. }) => {
            emit_install_status(app, instance, "verifying", "Файлы проверены (SHA1 OK)", None);
        }
        Event::ConsoleOutput(line) => {
            let stream = match line.stream {
                ConsoleStream::Stdout => "stdout",
                ConsoleStream::Stderr => "stderr",
            };
            let _ = app.emit(
                "game-log",
                serde_json::json!({
                    "instance": instance,
                    "stream": stream,
                    "line": line.line,
                }),
            );
        }
        _ => {}
    }
}

fn handle_lighty_event(app: &AppHandle, instance: &str, event: &Event) {
    match event {
        Event::ConsoleOutput(line) => {
            let stream = match line.stream {
                ConsoleStream::Stdout => "stdout",
                ConsoleStream::Stderr => "stderr",
            };
            let _ = app.emit(
                "game-log",
                serde_json::json!({
                    "instance": instance,
                    "stream": stream,
                    "line": line.line,
                }),
            );
        }
        Event::InstanceExited(_) => {
            emit_status(app, instance, "stopped", "Game exited", Some(1.0));
        }
        Event::Modloader(me) => {
            let msg = format!("{me:?}");
            emit_status(app, instance, "installing", msg, None);
        }
        _ => {
            // Other events (download progress, auth, java, loader, etc.)
        }
    }
}

fn extract_mrpack_background(mrpack_path: &std::path::Path, hash: &str) -> Option<std::path::PathBuf> {
    let cache_dir = std::env::temp_dir().join("ravelauncher-mrpacks");
    let _ = std::fs::create_dir_all(&cache_dir);
    let out_path = cache_dir.join(format!("{hash}.background.png"));

    let file = std::fs::File::open(mrpack_path).ok()?;
    let mut archive = zip::ZipArchive::new(file).ok()?;

    // Look for background.png in root (or any path ending with background.png)
    let mut target_idx = None;
    for i in 0..archive.len() {
        // zip 3.x+: ZipFile::name() returns Result<Cow<'_, str>, ZipError>
        let name = match archive.by_index(i) {
            Ok(f) => f.name().map(|n| n.to_string()).unwrap_or_default(),
            Err(_) => continue,
        };
        let lower = name.to_lowercase();
        if lower == "background.png" || lower.ends_with("/background.png") {
            // Prefer root
            if lower == "background.png" {
                target_idx = Some(i);
                break;
            }
            if target_idx.is_none() {
                target_idx = Some(i);
            }
        }
    }

    let idx = target_idx?;
    let mut entry = archive.by_index(idx).ok()?;
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut buf).ok()?;
    std::fs::write(&out_path, &buf).ok()?;
    Some(out_path)
}

pub fn get_cached_background(download_url: &str) -> Option<String> {
    let hash = simple_hash(download_url);
    let cache_dir = std::env::temp_dir().join("ravelauncher-mrpacks");
    let path = cache_dir.join(format!("{hash}.background.png"));
    let bytes = std::fs::read(path).ok()?;
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes);
    Some(format!("data:image/png;base64,{b64}"))
}

#[derive(Debug, Clone)]
struct MrpackInfo {
    minecraft: String,
    loader: Loader,
    loader_version: String,
}

fn read_mrpack_info(path: &std::path::Path) -> Result<MrpackInfo> {
    let file = std::fs::File::open(path).with_context(|| format!("failed to open mrpack: {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file).context("failed to read mrpack as zip")?;
    let mut index_file = archive.by_name("modrinth.index.json").context("modrinth.index.json not found in mrpack")?;
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut index_file, &mut buf).context("failed to read modrinth.index.json")?;
    let v: serde_json::Value = serde_json::from_str(&buf).context("failed to parse modrinth.index.json")?;

    let deps = v.get("dependencies").and_then(|d| d.as_object()).context("missing dependencies in modrinth.index.json")?;
    let minecraft = deps.get("minecraft").and_then(|x| x.as_str()).unwrap_or("1.20.1").to_string();

    let (loader, loader_version) = if let Some(ver) = deps.get("fabric-loader").and_then(|x| x.as_str()) {
        (Loader::Fabric, ver.to_string())
    } else if let Some(ver) = deps.get("quilt-loader").and_then(|x| x.as_str()) {
        (Loader::Quilt, ver.to_string())
    } else if let Some(ver) = deps.get("neoforge").and_then(|x| x.as_str()) {
        (Loader::NeoForge, ver.to_string())
    } else if let Some(ver) = deps.get("forge").and_then(|x| x.as_str()) {
        (Loader::Forge, ver.to_string())
    } else {
        (Loader::Vanilla, String::new())
    };

    Ok(MrpackInfo { minecraft, loader, loader_version })
}

async fn prepare_mrpack_url(url: &str) -> Result<(String, Option<tokio::sync::oneshot::Sender<()>>, std::path::PathBuf)> {
    // Маркер cache-bust (rl=) не должен влиять на разрешение локальных путей
    // и на ключи кэша: фронтенд запрашивает get_modpack_background с чистым
    // download_url, поэтому всё ключуется по очищенному URL.
    let base_url = strip_cache_bust(url);

    // For local files, serve via localhost so lighty's HTTP downloader can fetch them.
    if let Ok(parsed) = url::Url::parse(&base_url) {
        if parsed.scheme() == "file" {
            if let Ok(path) = parsed.to_file_path() {
                ensure_background_extracted(&path, &simple_hash(&base_url));
                let (serve_url, tx) = serve_local_file(&path).await?;
                return Ok((serve_url, tx, path));
            }
        }
    }
    if base_url.starts_with('/') {
        let p = std::path::PathBuf::from(&base_url);
        if p.exists() {
            ensure_background_extracted(&p, &simple_hash(&base_url));
            let (serve_url, tx) = serve_local_file(&p).await?;
            return Ok((serve_url, tx, p));
        }
    }

    // For remote URLs, download to cache and serve locally. This avoids issues with
    // Google Drive confirmations and gives us control over caching.
    let cache_dir = std::env::temp_dir().join("ravelauncher-mrpacks");
    tokio::fs::create_dir_all(&cache_dir).await.context("failed to create mrpack cache dir")?;

    let hash = simple_hash(&base_url);
    let file_path = cache_dir.join(format!("{hash}.mrpack"));

    // Re-download when the caller appended a cache-bust marker (modpack update),
    // or when the file is not cached yet.
    let force = url != base_url;
    if force || !file_path.exists() {
        download_file_to(&base_url, &file_path)
            .await
            .with_context(|| format!("failed to download mrpack: {base_url}"))?;
    } else {
        // Cached file may be garbage from a previous failed attempt (e.g. an
        // HTML page saved instead of a zip) — in that case the install would
        // fail with "Could not find EOCD" forever. Validate and re-download.
        let cached = tokio::fs::read(&file_path).await.unwrap_or_default();
        if !is_zip_bytes(&cached) {
            download_file_to(&base_url, &file_path)
                .await
                .with_context(|| format!("failed to download mrpack (cached file was not a valid zip): {base_url}"))?;
        }
    }

    ensure_background_extracted(&file_path, &hash);

    let (serve_url, tx) = serve_local_file(&file_path).await?;
    Ok((serve_url, tx, file_path))
}

fn strip_cache_bust(url: &str) -> String {
    // Remove the `rl=` query parameter we append on modpack updates,
    // keeping all other parameters intact.
    if let Ok(mut parsed) = url::Url::parse(url) {
        let has_marker = parsed.query_pairs().any(|(k, _)| k == "rl");
        if has_marker {
            let kept: Vec<(String, String)> = parsed
                .query_pairs()
                .filter(|(k, _)| k != "rl")
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect();
            parsed.set_query(None);
            if !kept.is_empty() {
                {
                    let mut qp = parsed.query_pairs_mut();
                    for (k, v) in &kept {
                        qp.append_pair(k, v);
                    }
                }
            }
            return parsed.to_string();
        }
    }
    url.to_string()
}

fn ensure_background_extracted(mrpack_path: &std::path::Path, hash: &str) {
    let cache_dir = std::env::temp_dir().join("ravelauncher-mrpacks");
    let _ = std::fs::create_dir_all(&cache_dir);
    let bg_path = cache_dir.join(format!("{hash}.background.png"));
    if !bg_path.exists() {
        let _ = extract_mrpack_background(mrpack_path, hash);
    }
}

fn simple_hash(s: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

/// Похоже ли тело ответа на HTML-страницу (не на бинарный файл)?
/// Смотрим на содержимое, а не только на Content-Type: некоторые хостинги
/// отдают HTML-заглушку с неверным/отсутствующим Content-Type.
fn is_html_body(bytes: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_lowercase();
    let trimmed = head.trim_start();
    trimmed.starts_with("<!doctype html") || trimmed.starts_with("<html") || head.contains("<head>")
}

/// Валидный ли это zip-архив? Проверяем сигнатуру "PK" в начале и EOCD
/// (PK\x05\x06) в хвосте — именно отсутствие EOCD даёт ошибку
/// "invalid Zip archive: Could not find EOCD".
fn is_zip_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 22 || &bytes[..2] != b"PK" {
        return false;
    }
    let start = bytes.len().saturating_sub(65_557);
    bytes[start..]
        .windows(4)
        .any(|w| w == [0x50, 0x4b, 0x05, 0x06])
}

/// Убедиться, что скачанные байты — это zip; иначе дать понятную ошибку
/// с первыми байтами (чтобы было видно, что пришла HTML-страница и т.п.).
fn ensure_zip_bytes(bytes: &[u8]) -> Result<()> {
    if is_zip_bytes(bytes) {
        return Ok(());
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(120)])
        .replace('\n', " ")
        .replace('\r', "");
    Err(anyhow!(
        "downloaded file is not a valid zip/mrpack ({} bytes, starts with: \"{head}\") — \
         the URL probably leads to an HTML page (authorization/confirmation) instead of the file",
        bytes.len()
    ))
}

/// Достать fileId из ссылки Google Drive: /file/d/<id>/, ?id=<id>, open?id=.
fn extract_drive_id_from_url(url: &str) -> Option<String> {
    if let Some(c) = regex::Regex::new(r"/file/d/([a-zA-Z0-9_-]{10,})")
        .ok()?
        .captures(url)
    {
        return Some(c.get(1).unwrap().as_str().to_string());
    }
    regex::Regex::new(r"[?&]id=([a-zA-Z0-9_-]{10,})")
        .ok()?
        .captures(url)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

/// Из HTML-страницы подтверждения Google Drive достать URL формы
/// (drive.usercontent.google.com/download?...) вместе со скрытыми полями.
fn extract_drive_form_url(body: &str) -> Option<String> {
    let re = regex::Regex::new(r#"action="(https://drive\.usercontent\.google\.com/download\?[^"]+)""#).ok()?;
    let mut url = re.captures(body)?.get(1)?.as_str().replace("&amp;", "&");

    let pair_re = regex::Regex::new(r#"<input type="hidden" name="([^"]+)" value="([^"]*)""#).ok()?;
    let mut missing = String::new();
    for cap in pair_re.captures_iter(body) {
        let k = cap.get(1).unwrap().as_str();
        let v = cap.get(2).unwrap().as_str();
        if !url.contains(&format!("{k}=")) {
            missing.push_str(&format!("&{k}={v}"));
        }
    }
    if !missing.is_empty() {
        url.push_str(&missing);
    }
    Some(url)
}

/// Скачать файл по URL. Умеет проходить страницы подтверждения Google Drive
/// и не пишет в кэш мусор: перед записью проверяет, что это zip.
async fn download_file_to(url: &str, dest: &std::path::Path) -> Result<()> {
    let client = reqwest::Client::builder()
        .user_agent("RaveLauncher/0.1")
        .redirect(reqwest::redirect::Policy::limited(15))
        .cookie_store(true)
        .timeout(std::time::Duration::from_secs(1800))
        .build()
        .context("failed to build HTTP client")?;

    // Очередь кандидатов: сам URL + прямые ссылки Google Drive (старый и
    // новый эндпоинты) — они работают без HTML-подтверждения в большинстве
    // случаев, включая большие файлы с virus-scan warning.
    let mut queue: Vec<String> = vec![url.to_string()];
    if let Some(id) = extract_drive_id_from_url(url) {
        queue.push(format!(
            "https://drive.usercontent.google.com/download?id={id}&export=download&confirm=t"
        ));
        queue.push(format!(
            "https://drive.google.com/uc?export=download&confirm=t&id={id}"
        ));
    }

    let mut last_html: Option<(usize, String)> = None;
    let mut idx = 0;

    while idx < queue.len() && idx < 6 {
        let candidate = queue[idx].clone();
        idx += 1;

        let mut resp = client
            .get(&candidate)
            .send()
            .await
            .with_context(|| format!("GET failed: {candidate}"))?;
        resp = resp
            .error_for_status()
            .with_context(|| format!("HTTP error for {candidate}"))?;

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        let bytes = resp
            .bytes()
            .await
            .with_context(|| format!("failed to read response body: {candidate}"))?;

        let looks_html = content_type.contains("text/html") || is_html_body(&bytes);
        if looks_html {
            // Страница подтверждения Drive: достаём из неё прямую ссылку
            // (форма drive.usercontent.google.com/download?...) и пробуем её.
            let body = String::from_utf8_lossy(&bytes);
            if let Some(next) = extract_drive_form_url(&body) {
                if !queue.contains(&next) {
                    queue.push(next);
                }
            }
            last_html = Some((bytes.len(), candidate));
            continue;
        }

        // Это не HTML: прежде чем писать в кэш, убеждаемся, что это zip.
        // Иначе битый файл "отравит" кэш и ошибка EOCD будет повторяться.
        ensure_zip_bytes(&bytes)?;
        tokio::fs::write(dest, &bytes)
            .await
            .context("failed to write mrpack file")?;
        return Ok(());
    }

    if let Some((len, from)) = last_html {
        return Err(anyhow!(
            "download returned an HTML page ({len} bytes from {from}) instead of the modpack file; \
             the link may require manual confirmation/authorization or is not a direct download"
        ));
    }
    Err(anyhow!("failed to download mrpack: {url}"))
}

async fn serve_local_file(path: &std::path::Path) -> Result<(String, Option<tokio::sync::oneshot::Sender<()>>)> {
    let data = tokio::fs::read(path).await.with_context(|| format!("failed to read file: {}", path.display()))?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.context("failed to bind local server")?;
    let addr = listener.local_addr().context("failed to get local addr")?;
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();

    let data = std::sync::Arc::new(data);
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut rx => break,
                accept = listener.accept() => {
                    let Ok((mut socket, _)) = accept else { break; };
                    let data = data.clone();
                    tauri::async_runtime::spawn(async move {
                        use tokio::io::{AsyncReadExt, AsyncWriteExt};
                        let mut buf = [0u8; 4096];
                        let _ = socket.read(&mut buf).await;
                        let header = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            data.len()
                        );
                        let _ = socket.write_all(header.as_bytes()).await;
                        let _ = socket.write_all(&data).await;
                        let _ = socket.shutdown().await;
                    });
                }
            }
        }
    });

    Ok((format!("http://127.0.0.1:{}/modpack.mrpack", addr.port()), Some(tx)))
}

pub fn init_lighty() -> Result<()> {
    AppState::init("RaveLauncher").context("Failed to initialize LightyLauncher state")?;
    Ok(())
}
