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

/* ---------- Описание сборки (description.txt в корне .mrpack) ---------- */

/// Текст описания для карточки сборки.
///
/// Полная выгрузка архива не нужна: локальный или уже скачанный при
/// установке файл открывается напрямую, удалённый читается по HTTP Range
/// (хвост zip + центральный каталог + сам файл — единицы КБ). Результат
/// кэшируется в temp рядом с фоном, поэтому архив опрашивается один раз.
/// Пустой кэш-файл означает "описания нет".
pub async fn get_description(download_url: &str) -> Option<String> {
    let base_url = strip_cache_bust(download_url);
    let hash = simple_hash(&base_url);
    let cache_dir = std::env::temp_dir().join("ravelauncher-mrpacks");
    let _ = std::fs::create_dir_all(&cache_dir);
    let out_path = cache_dir.join(format!("{hash}.description.txt"));

    if let Ok(text) = std::fs::read_to_string(&out_path) {
        return Some(text);
    }

    // Локальный .mrpack (file:// либо абсолютный путь из локального источника).
    if let Some(path) = local_mrpack_path(&base_url) {
        return match read_description_file(&path) {
            Ok(res) => store_description(&out_path, res),
            Err(_) => None,
        };
    }

    // Архив, уже скачанный при установке или запуске.
    let cached = cache_dir.join(format!("{hash}.mrpack"));
    if cached.exists() {
        if let Ok(res) = read_description_file(&cached) {
            return store_description(&out_path, res);
        }
        // Кэш не читается — пробуем удалённо.
    }

    if !base_url.starts_with("http://") && !base_url.starts_with("https://") {
        return None;
    }

    // reqwest::blocking блокирует поток — только в spawn_blocking.
    let url = base_url.clone();
    let res = tauri::async_runtime::spawn_blocking(move || read_description_remote(&url))
        .await
        .ok()?;
    match res {
        Ok(res) => store_description(&out_path, res),
        Err(_) => None,
    }
}

fn local_mrpack_path(base_url: &str) -> Option<std::path::PathBuf> {
    if let Ok(parsed) = url::Url::parse(base_url) {
        if parsed.scheme() == "file" {
            return parsed.to_file_path().ok();
        }
    }
    if base_url.starts_with('/') {
        let p = std::path::PathBuf::from(base_url);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Ok(None) — в архиве нет description.txt: пишем пустой маркер, чтобы не
/// открывать его повторно. Непрочитанный архив не кэшируем — попробуем позже.
fn store_description(path: &std::path::Path, res: Option<String>) -> Option<String> {
    let text = res.unwrap_or_default();
    let _ = std::fs::write(path, &text);
    if text.is_empty() { None } else { Some(text) }
}

/// Ok(None) — в архиве нет description.txt; Err — архив не открылся.
fn read_description_file(path: &std::path::Path) -> Result<Option<String>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open mrpack: {}", path.display()))?;
    let archive = zip::ZipArchive::new(file).context("failed to read mrpack as zip")?;
    description_from_archive(archive)
}

fn read_description_remote(url: &str) -> Result<Option<String>> {
    let client = reqwest::blocking::Client::builder()
        .user_agent("RaveLauncher/0.1")
        .redirect(reqwest::redirect::Policy::limited(10))
        .build()
        .context("failed to build HTTP client")?;

    // Пробный Range-запрос даёт размер архива (206 + Content-Range).
    let probe = client
        .get(url)
        .header("Range", "bytes=0-0")
        .send()
        .with_context(|| format!("failed to probe mrpack: {url}"))?;
    let status = probe.status();
    let total = if status.as_u16() == 206 {
        let cr = probe
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default();
        cr.rsplit('/')
            .next()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .ok_or_else(|| anyhow!("bad Content-Range header: {cr}"))?
    } else if status.is_success() {
        // Сервер игнорирует Range: качать сотни МБ ради описания нельзя.
        return Err(anyhow!("server does not support HTTP Range requests"));
    } else {
        return Err(anyhow!("mrpack probe returned {status}"));
    };
    drop(probe);

    let reader = HttpRangeReader { client, url: url.to_string(), len: total, pos: 0 };
    description_from_archive(zip::ZipArchive::new(reader)?)
}

fn description_from_archive<R: std::io::Read + std::io::Seek>(
    mut archive: zip::ZipArchive<R>,
) -> Result<Option<String>> {
    // description.txt лежит в корне архива; регистр имени не важен.
    let mut target = None;
    for i in 0..archive.len() {
        let name = match archive.by_index(i) {
            Ok(f) => f.name().map(|n| n.to_string()).unwrap_or_default(),
            Err(_) => continue,
        };
        if name.contains('/') {
            continue;
        }
        if name.eq_ignore_ascii_case("description.txt") {
            target = Some(i);
            break;
        }
    }
    let Some(idx) = target else { return Ok(None) };

    let mut entry = archive.by_index(idx)?;
    let mut buf = Vec::new();
    std::io::Read::read_to_end(&mut entry, &mut buf)?;
    Ok(Some(normalize_description(&buf)))
}

/// Текст для карточки: кодировка, переводы строк, ограничение длины.
fn normalize_description(bytes: &[u8]) -> String {
    let text = decode_description(bytes);
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim();
    const MAX_CHARS: usize = 4000;
    if text.chars().count() > MAX_CHARS {
        let mut out: String = text.chars().take(MAX_CHARS).collect();
        out.push('…');
        out
    } else {
        text.to_string()
    }
}

fn decode_description(bytes: &[u8]) -> String {
    if let Some(body) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]) {
        return String::from_utf8_lossy(body).into_owned();
    }
    // UTF-16 (старый Notepad): BOM + little/big endian.
    if bytes.len() >= 2 && (bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])) {
        let little = bytes[1] == 0xFE;
        let units: Vec<u16> = bytes[2..]
            .chunks_exact(2)
            .map(|c| {
                if little { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }
            })
            .collect();
        return String::from_utf16_lossy(&units);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        // cp1251 и прочее — показываем как есть, лучше чем ничего.
        Err(_) => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// Читатель zip поверх HTTP Range: отдаёт только запрошенные куски,
/// поэтому описание достаётся из архива любого размера без выгрузки.
struct HttpRangeReader {
    client: reqwest::blocking::Client,
    url: String,
    len: u64,
    pos: u64,
}

impl std::io::Read for HttpRangeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() || self.pos >= self.len {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.len - self.pos) as usize;
        let end = self.pos + want as u64 - 1;
        let resp = self
            .client
            .get(&self.url)
            .header("Range", format!("bytes={}-{}", self.pos, end))
            .send()
            .map_err(io_err)?;
        if resp.status().as_u16() != 206 {
            return Err(std::io::Error::other(format!(
                "Range request failed: {}",
                resp.status()
            )));
        }
        let bytes = resp.bytes().map_err(io_err)?;
        let n = bytes.len().min(want);
        buf[..n].copy_from_slice(&bytes[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl std::io::Seek for HttpRangeReader {
    fn seek(&mut self, from: std::io::SeekFrom) -> std::io::Result<u64> {
        let target = match from {
            std::io::SeekFrom::Start(n) => n as i64,
            std::io::SeekFrom::End(n) => self.len as i64 + n,
            std::io::SeekFrom::Current(n) => self.pos as i64 + n,
        };
        if target < 0 {
            return Err(std::io::Error::other("seek before start of file"));
        }
        self.pos = target as u64;
        Ok(self.pos)
    }
}

fn io_err(e: reqwest::Error) -> std::io::Error {
    std::io::Error::other(e.to_string())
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
    LIGHTY_READY.store(true, std::sync::atomic::Ordering::SeqCst);
    Ok(())
}

/// Инициализировано ли хранилище инстансов (см. [`init_lighty`]).
static LIGHTY_READY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Папка инстанса на диске: `<data_dir>/<instance_name>`.
///
/// `None`, если lighty не инициализирован — вместо паники из `AppState::paths()`
/// вызывающий код получает обычную ошибку.
pub fn instance_dir(instance_name: &str) -> Option<std::path::PathBuf> {
    if !LIGHTY_READY.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    Some(AppState::data_dir().join(instance_name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Собирает .mrpack (обычный zip) с заданными файлами во временную папку.
    fn write_pack(tag: &str, entries: &[(&str, &[u8])]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("ravelauncher-tests");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{tag}-{}.mrpack", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        for (name, data) in entries {
            zw.start_file(*name, opts).unwrap();
            zw.write_all(data).unwrap();
        }
        zw.finish().unwrap();
        path
    }

    #[test]
    fn reads_description_from_archive_root() {
        let path = write_pack(
            "root",
            &[("modrinth.index.json", b"{}"), ("description.txt", "Привет, мир!".as_bytes())],
        );
        assert_eq!(read_description_file(&path).unwrap().as_deref(), Some("Привет, мир!"));
    }

    #[test]
    fn description_is_root_only() {
        // overrides/description.txt — это не корень сборки.
        let path = write_pack("nested", &[("overrides/description.txt", "не то".as_bytes())]);
        assert_eq!(read_description_file(&path).unwrap(), None);
    }

    #[test]
    fn missing_description_is_none() {
        let path = write_pack("plain", &[("modrinth.index.json", b"{}")]);
        assert_eq!(read_description_file(&path).unwrap(), None);
    }

    #[test]
    fn normalize_handles_bom_crlf_utf16_and_limit() {
        let mut raw = vec![0xEF, 0xBB, 0xBF];
        raw.extend_from_slice(b"a\r\nb\rc");
        assert_eq!(normalize_description(&raw), "a\nb\nc");

        let mut utf16 = vec![0xFF, 0xFE];
        for unit in "описание".encode_utf16() {
            utf16.extend_from_slice(&unit.to_le_bytes());
        }
        assert_eq!(normalize_description(&utf16), "описание");

        let long = "x".repeat(5000);
        let out = normalize_description(long.as_bytes());
        assert_eq!(out.chars().count(), 4001); // 4000 символов + многоточие
        assert!(out.ends_with('…'));
    }

    /// Мини-HTTP-сервер с поддержкой Range — ровно то, что нужно HttpRangeReader.
    fn serve_range(body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut req = Vec::new();
                let mut chunk = [0u8; 2048];
                loop {
                    match stream.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => {
                            req.extend_from_slice(&chunk[..n]);
                            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                let text = String::from_utf8_lossy(&req).to_string();
                let range = text.lines().find_map(|line| {
                    let lower = line.to_ascii_lowercase();
                    lower.strip_prefix("range:").map(|v| v.trim().to_string())
                });
                let (status, payload, extra) = match range.as_deref().and_then(parse_bytes_range) {
                    Some((start, _)) if start < body.len() as u64 => {
                        let end = range
                            .as_deref()
                            .and_then(parse_bytes_range)
                            .map(|(_, e)| e)
                            .unwrap_or(u64::MAX)
                            .min(body.len() as u64 - 1);
                        let slice = &body[start as usize..=end as usize];
                        (
                            "206 Partial Content",
                            slice.to_vec(),
                            format!("Content-Range: bytes {start}-{end}/{}\r\n", body.len()),
                        )
                    }
                    Some(_) => ("416 Range Not Satisfiable", Vec::new(), String::new()),
                    None => ("200 OK", body.clone(), String::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/zip\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
            }
        });
        format!("http://{addr}/pack.mrpack")
    }

    fn parse_bytes_range(v: &str) -> Option<(u64, u64)> {
        let v = v.strip_prefix("bytes=")?;
        let mut parts = v.splitn(2, '-');
        let start: u64 = parts.next()?.trim().parse().ok()?;
        let end = match parts.next()?.trim() {
            "" => u64::MAX,
            s => s.parse().ok()?,
        };
        Some((start, end))
    }

    #[test]
    fn reads_description_over_http_range() {
        let path = write_pack("remote", &[("description.txt", "Удалённое описание".as_bytes())]);
        let url = serve_range(std::fs::read(&path).unwrap());
        let got = read_description_remote(&url).unwrap();
        assert_eq!(got.as_deref(), Some("Удалённое описание"));
    }

    #[tokio::test]
    async fn get_description_reads_local_file_and_caches() {
        let path = write_pack("local", &[("description.txt", "Локальное".as_bytes())]);
        let url = url::Url::from_file_path(&path).unwrap().to_string();

        assert_eq!(get_description(&url).await.as_deref(), Some("Локальное"));

        // Повторный запрос идёт из кэша, а не из архива.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(get_description(&url).await.as_deref(), Some("Локальное"));
    }
}
