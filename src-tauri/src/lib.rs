mod config;
mod launcher;
mod source;

use config::{AppConfig, InstalledModpack};
use launcher::{LauncherManager, LauncherSnapshot};
use source::RemoteModpack;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::Manager;

struct AppData {
    data_dir: PathBuf,
    config: Mutex<AppConfig>,
    launcher: LauncherManager,
}

#[tauri::command]
fn get_config(state: tauri::State<'_, AppData>) -> Result<AppConfig, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?;
    Ok(cfg.clone())
}

/// Панель "СТАТУС" (лог, задача) показывается только в dev-сборке;
/// в release фронтенд скрывает её по результату этой команды.
#[tauri::command]
fn is_dev_build() -> bool {
    cfg!(debug_assertions)
}

#[tauri::command]
fn set_nickname(nickname: String, state: tauri::State<'_, AppData>) -> Result<AppConfig, String> {
    let nick = nickname.trim().to_string();
    if nick.is_empty() {
        return Err("Nickname cannot be empty".into());
    }
    if nick.len() > 32 {
        return Err("Nickname is too long (max 32 characters)".into());
    }
    let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
    cfg.nickname = Some(nick);
    config::save(&state.data_dir, &cfg).map_err(|e| format!("{e:#}"))?;
    Ok(cfg.clone())
}

#[tauri::command]
fn set_source_url(url: String, state: tauri::State<'_, AppData>) -> Result<AppConfig, String> {
    let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
    cfg.source_url = url.trim().to_string();
    config::save(&state.data_dir, &cfg).map_err(|e| format!("{e:#}"))?;
    Ok(cfg.clone())
}

/// Память Java: min = -Xms, max = -Xmx (в MiB).
/// Значения зажимаются в [256; 32768], min > max меняются местами.
#[tauri::command]
fn set_memory(min_mb: u32, max_mb: u32, state: tauri::State<'_, AppData>) -> Result<AppConfig, String> {
    let min = min_mb.clamp(config::MIN_MEMORY_LIMIT_MB, config::MAX_MEMORY_LIMIT_MB);
    let max = max_mb.clamp(config::MIN_MEMORY_LIMIT_MB, config::MAX_MEMORY_LIMIT_MB);
    let (min, max) = if min > max { (max, min) } else { (min, max) };
    let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
    cfg.min_memory_mb = min;
    cfg.max_memory_mb = max;
    config::save(&state.data_dir, &cfg).map_err(|e| format!("{e:#}"))?;
    Ok(cfg.clone())
}

#[tauri::command]
async fn list_remote_modpacks(state: tauri::State<'_, AppData>) -> Result<Vec<RemoteModpack>, String> {
    let source_url = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.source_url.clone()
    };
    let mut list = source::fetch_modpacks(&source_url)
        .await
        .map_err(|e| format!("{e:#}"))?;
    // Папка инстанса могла остаться без записи в конфиге (старая версия,
    // потерянный конфиг) — такую сборку карточка должна показывать
    // установленной, иначе кнопка вечно «УСТАНОВИТЬ».
    for mp in &mut list {
        let name = sanitize_instance_name(&mp.name, &mp.id);
        mp.instance_exists = launcher::instance_dir(&name).map(|d| d.exists()).unwrap_or(false);
    }
    Ok(list)
}

#[tauri::command]
fn list_installed(state: tauri::State<'_, AppData>) -> Result<Vec<InstalledModpack>, String> {
    let cfg = state.config.lock().map_err(|e| e.to_string())?;
    Ok(cfg.installed.clone())
}

#[tauri::command]
fn get_modpack_background(download_url: String) -> Option<String> {
    launcher::get_cached_background(&download_url)
}

/// Описание сборки для карточки: `description.txt` из корня архива `.mrpack`.
/// Лениво и с кэшем на диске; если прочитать не вышло — `None` (без ошибки).
#[tauri::command]
async fn get_modpack_description(download_url: String) -> Option<String> {
    launcher::get_description(&download_url).await
}

/// Запущенные и устанавливаемые в данный момент инстансы (для восстановления
/// состояния UI после перезапуска лаунчера).
#[tauri::command]
async fn launcher_state(state: tauri::State<'_, AppData>) -> Result<LauncherSnapshot, String> {
    Ok(state.launcher.snapshot().await)
}

/// Закрыть запущенную игру (кнопка "ЗАКРЫТЬ"): SIGTERM/taskkill по PID,
/// который мы запомнили из события lighty InstanceLaunched.
#[tauri::command]
async fn kill_instance(instance_name: String, state: tauri::State<'_, AppData>) -> Result<(), String> {
    state
        .launcher
        .kill_instance(&instance_name)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Если удалённый маркер сборки изменился — добавляем cache-bust (rl=),
/// чтобы lighty перекачал архив и переустановил сборку.
fn resolve_download_url(state: &tauri::State<'_, AppData>, modpack: &RemoteModpack) -> String {
    let cfg = match state.config.lock() {
        Ok(c) => c,
        Err(_) => return modpack.download_url.clone(),
    };
    let prev_marker = cfg
        .installed
        .iter()
        .find(|i| i.id == modpack.id)
        .and_then(|i| i.remote_marker.clone());
    let changed = match (&prev_marker, &modpack.modified) {
        (Some(a), Some(b)) => a != b,
        _ => false,
    };
    if !changed {
        return modpack.download_url.clone();
    }
    let sep = if modpack.download_url.contains('?') { "&" } else { "?" };
    let marker = modpack
        .modified
        .clone()
        .unwrap_or_else(|| chrono::Utc::now().timestamp().to_string());
    let safe_marker: String = marker.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    format!("{}{}rl={}", modpack.download_url, sep, safe_marker)
}

/// Записать сборку как установленную в конфиг.
fn record_installed(
    state: &tauri::State<'_, AppData>,
    modpack: &RemoteModpack,
    instance_name: &str,
) -> Result<(), String> {
    let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
    let record = InstalledModpack {
        id: modpack.id.clone(),
        name: modpack.name.clone(),
        instance_name: instance_name.to_string(),
        download_url: modpack.download_url.clone(),
        file_name: modpack.file_name.clone(),
        installed_at: chrono::Utc::now().to_rfc3339(),
        remote_marker: modpack.modified.clone(),
    };
    if let Some(existing) = cfg.installed.iter_mut().find(|i| i.id == modpack.id) {
        *existing = record;
    } else {
        cfg.installed.push(record);
    }
    config::save(&state.data_dir, &cfg).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn install_modpack(
    app: tauri::AppHandle,
    modpack: RemoteModpack,
    state: tauri::State<'_, AppData>,
) -> Result<(), String> {
    let instance_name = sanitize_instance_name(&modpack.name, &modpack.id);
    let download_url = resolve_download_url(&state, &modpack);
    record_installed(&state, &modpack, &instance_name)?;

    let launcher = state.launcher.clone();
    launcher
        .install_pack(app, instance_name, download_url)
        .await
        .map_err(|e| format!("{e:#}"))
}

/// Удалить установленную сборку с диска: папка инстанса lighty
/// (`AppState::data_dir/<instance_name>` — Minecraft, моды, сохранения)
/// плюс её запись в конфиге. Запущенную или устанавливаемую сборку
/// удалить нельзя.
#[tauri::command]
async fn remove_modpack(modpack: RemoteModpack, state: tauri::State<'_, AppData>) -> Result<(), String> {
    // Имя инстанса берём из записи в конфиге, а если её нет (папка осталась
    // от старой версии), считаем ровно так же, как при установке.
    let recorded = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.installed
            .iter()
            .find(|r| r.id == modpack.id)
            .map(|r| r.instance_name.clone())
    };
    let instance_name =
        recorded.unwrap_or_else(|| sanitize_instance_name(&modpack.name, &modpack.id));

    if state.launcher.is_busy(&instance_name).await {
        return Err("Инстанс запущен или устанавливается — сначала закройте игру".into());
    }

    // Папка инстанса живёт в data_dir lighty (не путать с app_data_dir Tauri).
    let dir = launcher::instance_dir(&instance_name)
        .ok_or_else(|| "Хранилище инстансов недоступно".to_string())?;

    let had_record = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        cfg.installed.iter().any(|r| r.id == modpack.id)
    };
    let had_dir = dir.exists();
    if !had_record && !had_dir {
        return Err("Сборка не установлена".into());
    }

    if had_dir {
        std::fs::remove_dir_all(&dir)
            .map_err(|e| format!("Не удалось удалить папку {}: {e}", dir.display()))?;
    }

    let mut cfg = state.config.lock().map_err(|e| e.to_string())?;
    cfg.installed.retain(|r| r.id != modpack.id);
    config::save(&state.data_dir, &cfg).map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn launch_modpack(
    app: tauri::AppHandle,
    modpack: RemoteModpack,
    state: tauri::State<'_, AppData>,
) -> Result<(), String> {
    let (nickname, min_mem, max_mem) = {
        let cfg = state.config.lock().map_err(|e| e.to_string())?;
        let nick = cfg
            .nickname
            .clone()
            .filter(|n| !n.trim().is_empty())
            .ok_or_else(|| "Nickname is not set".to_string())?;
        (nick, cfg.min_memory_mb, cfg.max_memory_mb)
    };

    let instance_name = sanitize_instance_name(&modpack.name, &modpack.id);
    let download_url = resolve_download_url(&state, &modpack);
    record_installed(&state, &modpack, &instance_name)?;

    let launcher = state.launcher.clone();
    launcher
        .launch_instance(app, instance_name, nickname, download_url, min_mem, max_mem)
        .await
        .map_err(|e| format!("{e:#}"))
}

fn sanitize_instance_name(name: &str, id: &str) -> String {
    let mut s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if s.is_empty() {
        s = "instance".into();
    }
    if s.len() > 40 {
        s.truncate(40);
    }
    let suffix = if id.len() >= 8 { &id[..8] } else { id };
    format!("{s}-{suffix}")
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let data_dir = app
                .path()
                .app_data_dir()
                .map_err(|e| -> Box<dyn std::error::Error> { Box::new(e) })?;
            std::fs::create_dir_all(&data_dir)?;

            let cfg = config::load(&data_dir).unwrap_or_default();
            config::save(&data_dir, &cfg)?;

            // Init lighty-launcher global state. Use a dedicated dir under app data.
            let lighty_dir = data_dir.join("launcher-data");
            std::fs::create_dir_all(&lighty_dir)?;
            // lighty AppState::init sets its own dirs; it takes an app name.
            // We init with our name; it will use platform-standard dirs. That's fine.
            if let Err(e) = launcher::init_lighty() {
                eprintln!("Warning: failed to init lighty-launcher: {e:#}");
            }

            app.manage(AppData {
                data_dir,
                config: Mutex::new(cfg),
                launcher: LauncherManager::new(),
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            set_nickname,
            set_source_url,
            set_memory,
            is_dev_build,
            list_remote_modpacks,
            list_installed,
            launch_modpack,
            install_modpack,
            remove_modpack,
            kill_instance,
            launcher_state,
            get_modpack_background,
            get_modpack_description,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
