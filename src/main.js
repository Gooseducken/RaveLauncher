/* ============================================================
   RaveLauncher — The World Machine edition
   Логика 1:1 с оригиналом: все invoke-команды и события Tauri
   сохранены. Изменения: выбор сборки кликом + большая кнопка
   "ИГРАТЬ" снизу + фоновая картинка под выбранную сборку
   (команда get_modpack_background, фолбэк — ./background.png).
   Дополнительно: панель "СТАТУС" видна только в dev-сборке
   (is_dev_build), в настройках — память Java (-Xms/-Xmx).

   Новое: сборка скачивается/обновляется отдельной кнопкой
   "УСТАНОВИТЬ" на карточке (событие install-status; после
   установки ставится фон и проверяется целостность файлов).
   Кнопка "УДАЛИТЬ" (рядом с установкой) удаляет папку сборки
   с диска — через подтверждение в модалке (remove_modpack).
   Описание карточки — description.txt из корня .mrpack
   (get_modpack_description, лениво и с кэшем на диске).
   Большая кнопка превращается в "ЗАКРЫТЬ" во время игры и
   убивает процесс (kill_instance).
   ============================================================ */

const { invoke, listen } = (() => {
  // Мягкий мост: в браузере (вне Tauri) интерфейс не падает,
  // а команды просто возвращают ошибку.
  if (window.__TAURI__) {
    return {
      invoke: window.__TAURI__.core.invoke,
      listen: window.__TAURI__.event.listen,
    };
  }
  return {
    invoke: async (cmd) => {
      throw `Tauri bridge недоступен (команда: ${cmd})`;
    },
    listen: async () => {},
  };
})();

const DEMO = new URLSearchParams(window.location.search).has("demo");

const MEMORY_MIN_MB = 256;
const MEMORY_MAX_MB = 32768;
const MEMORY_STEP_MB = 512;

const els = {
  layout: document.getElementById("layout-main"),
  nicknameDisplay: document.getElementById("nickname-display"),
  sideNick: document.getElementById("side-nick"),
  sideSource: document.getElementById("side-source"),
  sideTask: document.getElementById("side-task"),
  sourceLabel: document.getElementById("source-label"),
  statusBar: document.getElementById("status-bar"),
  modpackList: document.getElementById("modpack-list"),
  logOutput: document.getElementById("log-output"),
  refreshBtn: document.getElementById("refresh-btn"),
  settingsBtn: document.getElementById("settings-btn"),
  modalOverlay: document.getElementById("modal-overlay"),
  modalTitle: document.getElementById("modal-title"),
  modalBody: document.getElementById("modal-body"),
  modalActions: document.getElementById("modal-actions"),
  // Новые элементы World Machine UI
  playBig: document.getElementById("play-big"),
  selectedLabel: document.getElementById("selected-label"),
  bgImage: document.getElementById("bg-image"),
};

let config = null;
let remoteModpacks = [];
let busyInstance = null;   // id сборки, которая запускается (ЗАПУСК...)
let runningPackId = null;  // id сборки, чья игра сейчас запущена (ЗАКРЫТЬ)
let installingId = null;   // id сборки, которая устанавливается через карточку
let deletingId = null;     // id сборки, которую удаляют с диска
let pollTimer = null;
let selectedModpack = null;
const bgCache = new Map(); // id модпака -> data:image/png;base64,...
const descCache = new Map(); // descKey(mp) -> описание ("" = описания нет)

/* ---------- Утилиты ---------- */

function escapeHtml(s) {
  return String(s)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function setStatus(message, type = "") {
  if (!message) {
    els.statusBar.textContent = "";
    els.statusBar.className = "status-bar hidden";
    return;
  }
  els.statusBar.textContent = message;
  els.statusBar.className = `status-bar ${type}`.trim();
}

// Лог живёт в dev-панели "СТАТУС"; в release она скрыта — просто молчим.
function logLine(line) {
  if (!els.logOutput) return;
  const ts = new Date().toLocaleTimeString();
  const prev = els.logOutput.textContent;
  const next = (prev ? prev + "\n" : "") + `[${ts}] ${line}`;
  const lines = next.split("\n");
  els.logOutput.textContent = lines.slice(-200).join("\n");
  els.logOutput.scrollTop = els.logOutput.scrollHeight;
}

function setSideTask(text) {
  if (els.sideTask) els.sideTask.textContent = text;
}

function updateUI() {
  const nick = config?.nickname || "";
  els.nicknameDisplay.textContent = nick ? nick : "Ник не задан";
  if (els.sideNick) els.sideNick.textContent = nick || "—";

  const src = config?.source_url || "";
  if (els.sideSource) els.sideSource.textContent = src || "—";
  els.sourceLabel.textContent = src ? src : "Источник не настроен";
}

/* Зеркало sanitize_instance_name из Rust: имя инстанса lighty.
   Нужно, чтобы фронтенд мог сопоставить id сборки с именем
   запущенного/устанавливаемого инстанса (kill_instance, launcher_state). */
function sanitizeInstanceName(name, id) {
  let s = String(name).split("").map((c) => /[a-zA-Z0-9\-_]/.test(c) ? c : "_").join("");
  if (!s) s = "instance";
  if (s.length > 40) s = s.slice(0, 40);
  const suffix = id.length >= 8 ? id.slice(0, 8) : id;
  return `${s}-${suffix}`;
}

function installedRecordFor(id) {
  return (config?.installed || []).find((r) => r && r.id === id) || null;
}

/* Ключ для кэша описаний: download_url есть не всегда (демо, битый манифест),
   поэтому запасной вариант — id сборки. */
function descKey(mp) {
  return mp.download_url || mp.id;
}

function idForInstanceName(name) {
  const rec = (config?.installed || []).find((r) => r && r.instance_name === name);
  return rec ? rec.id : null;
}

/* Локально обновить запись об установке (бэкенд делает то же самое). */
function upsertInstalledRecord(mp) {
  if (!config) return;
  const rec = {
    id: mp.id,
    name: mp.name,
    instance_name: sanitizeInstanceName(mp.name, mp.id),
    download_url: mp.download_url || "",
    file_name: mp.file_name || "",
    installed_at: new Date().toISOString(),
    remote_marker: mp.modified ?? null,
  };
  const existing = config.installed?.find((r) => r.id === mp.id);
  if (existing) Object.assign(existing, rec);
  else (config.installed = config.installed || []).push(rec);
}

/* ---------- Фон под выбранную сборку ---------- */

/* Цепочка фолбэков, если у сборки нет своего фона:
   1) ./background.png            (свой файл рядом с index.html)
   2) ./assets/background.png     (плейсхолдер в папке assets)
   3) ./background.svg            (встроенный плейсхолдер в стиле WM)
   4) градиент                    (если ни одного файла нет) */
const FALLBACK_BGS = ["./background.png", "./assets/background.png", "./background.svg"];
let currentBg = null;

function applyBackground(src) {
  const chain = src ? [src, ...FALLBACK_BGS] : FALLBACK_BGS;
  tryBg(chain);
}

function tryBg(chain) {
  const target = chain[0];
  if (!target) {
    // ни один фон не загрузился — остаётся градиентный фон
    currentBg = null;
    els.bgImage.style.display = "none";
    return;
  }
  currentBg = target;
  els.bgImage.style.display = "";
  els.bgImage.classList.add("is-loading");
  els.bgImage.onload = () => els.bgImage.classList.remove("is-loading");
  els.bgImage.onerror = () => {
    els.bgImage.classList.remove("is-loading");
    currentBg = null;
    tryBg(chain.slice(1));
  };
  els.bgImage.src = target;
}

async function setBackgroundForModpack(mp) {
  // Порядок: кэш -> команда Rust get_modpack_background -> заглушка.
  if (!mp) {
    applyBackground(null);
    return;
  }
  if (bgCache.has(mp.id)) {
    applyBackground(bgCache.get(mp.id));
    return;
  }
  const url = mp.download_url || mp.url || mp.file_path || null;
  if (!url) {
    if (!DEMO) logLine(`У сборки «${mp.name}» нет download_url — используется заглушка фона.`);
    applyBackground(null);
    return;
  }
  try {
    const dataUrl = await invoke("get_modpack_background", { downloadUrl: url });
    if (dataUrl && typeof dataUrl === "string") {
      bgCache.set(mp.id, dataUrl);
      applyBackground(dataUrl);
      logLine(`Фон сборки «${mp.name}» загружен.`);
    } else {
      // background.png в сборке не найден — оставляем заглушку
      applyBackground(null);
    }
  } catch (e) {
    if (!DEMO) logLine(`Фон сборки «${mp.name}» не получен — используется заглушка.`);
    applyBackground(null);
  }
}

/* ---------- Модалки ---------- */

function showModal(title, bodyHtml, actionsHtml) {
  els.modalTitle.textContent = title;
  els.modalBody.innerHTML = bodyHtml;
  els.modalActions.innerHTML = actionsHtml;
  els.modalOverlay.classList.remove("hidden");
}

function hideModal(force = false) {
  const mandatory = !document.getElementById("modal-cancel") && !force;
  if (mandatory) return;
  els.modalOverlay.classList.add("hidden");
  els.modalTitle.textContent = "";
  els.modalBody.innerHTML = "";
  els.modalActions.innerHTML = "";
}

function openNicknameModal(mandatory = false) {
  const current = config?.nickname || "";
  showModal(
    mandatory ? "Добро пожаловать" : "Сменить никнейм",
    `
      <p>${mandatory ? "Введите никнейм для игры. Лаунчер работает в офлайн-режиме — лицензия не требуется." : "Введите новый никнейм."}</p>
      <div class="field">
        <label for="nick-input">Никнейм</label>
        <input id="nick-input" type="text" maxlength="32" placeholder="Player" value="${escapeHtml(current)}" autocomplete="off" />
        <div class="hint">3–32 символа. Можно изменить позже в настройках.</div>
      </div>
    `,
    `
      ${mandatory ? "" : '<button class="btn" id="modal-cancel">Отмена</button>'}
      <button class="play-btn primary" id="modal-save-nick">Сохранить</button>
    `
  );

  const input = document.getElementById("nick-input");
  input?.focus();
  input?.select();

  document.getElementById("modal-cancel")?.addEventListener("click", hideModal);
  document.getElementById("modal-save-nick")?.addEventListener("click", async () => {
    const nick = input.value.trim();
    if (!nick) {
      setStatus("Никнейм не может быть пустым.", "error");
      return;
    }
    try {
      config = await invoke("set_nickname", { nickname: nick });
      updateUI();
      hideModal(true);
      setStatus(`Никнейм сохранён: ${nick}`, "ok");
      logLine(`Никнейм установлен: ${nick}`);
      if (mandatory) {
        await refreshModpacks();
      }
    } catch (e) {
      setStatus(String(e), "error");
    }
  });

  input?.addEventListener("keydown", (e) => {
    if (e.key === "Enter") document.getElementById("modal-save-nick")?.click();
  });
}

/* Степпер памяти: поле + стрелки ▲▼, шаг 512 MiB (как в IDE). */
function wireMemorySteppers() {
  document.querySelectorAll("#modal .step-btn").forEach((btn) => {
    btn.addEventListener("click", () => {
      const input = document.getElementById(btn.dataset.input);
      if (!input) return;
      const cur = Number(input.value) || 0;
      const next = Math.min(MEMORY_MAX_MB, Math.max(MEMORY_MIN_MB, cur + Number(btn.dataset.delta)));
      input.value = next;
    });
  });
}

function clampMemoryValue(v) {
  const n = Number(v);
  if (!Number.isFinite(n)) return null;
  return Math.round(Math.min(MEMORY_MAX_MB, Math.max(MEMORY_MIN_MB, n)));
}

function openSettingsModal() {
  const src = config?.source_url || "";
  const nick = config?.nickname || "";
  const minMem = clampMemoryValue(config?.min_memory_mb ?? 512) ?? 512;
  const maxMem = clampMemoryValue(config?.max_memory_mb ?? 4096) ?? 4096;
  showModal(
    "Настройки",
    `
      <div class="field">
        <label for="settings-nick">Никнейм</label>
        <input id="settings-nick" type="text" maxlength="32" value="${escapeHtml(nick)}" autocomplete="off" />
      </div>
      <div class="field">
        <label for="settings-source">Источник сборок (URL или путь)</label>
        <input id="settings-source" type="text" value="${escapeHtml(src)}" placeholder="https://example.com/modpacks/ или https://.../manifest.json" autocomplete="off" />
        <div class="hint">
          Поддерживаются: URL на manifest.json, HTTP-папка с .mrpack файлами (autoindex), публичная папка Google Drive, локальный путь к папке.
        </div>
      </div>
      <div class="field">
        <label for="mem-min-input">Минимальное использование памяти (-Xms)</label>
        <div class="stepper">
          <input id="mem-min-input" type="number" min="${MEMORY_MIN_MB}" max="${MEMORY_MAX_MB}" step="${MEMORY_STEP_MB}" value="${minMem}" />
          <span class="step-unit">MiB</span>
          <div class="step-buttons">
            <button type="button" class="step-btn" data-input="mem-min-input" data-delta="${MEMORY_STEP_MB}" title="+${MEMORY_STEP_MB} MiB">▲</button>
            <button type="button" class="step-btn" data-input="mem-min-input" data-delta="-${MEMORY_STEP_MB}" title="-${MEMORY_STEP_MB} MiB">▼</button>
          </div>
        </div>
        <div class="hint">Начальный объём heap Java (параметр -Xms), ${MEMORY_MIN_MB}–${MEMORY_MAX_MB} MiB.</div>
      </div>
      <div class="field">
        <label for="mem-max-input">Максимальное использование памяти (-Xmx)</label>
        <div class="stepper">
          <input id="mem-max-input" type="number" min="${MEMORY_MIN_MB}" max="${MEMORY_MAX_MB}" step="${MEMORY_STEP_MB}" value="${maxMem}" />
          <span class="step-unit">MiB</span>
          <div class="step-buttons">
            <button type="button" class="step-btn" data-input="mem-max-input" data-delta="${MEMORY_STEP_MB}" title="+${MEMORY_STEP_MB} MiB">▲</button>
            <button type="button" class="step-btn" data-input="mem-max-input" data-delta="-${MEMORY_STEP_MB}" title="-${MEMORY_STEP_MB} MiB">▼</button>
          </div>
        </div>
        <div class="hint">Предел heap Java (параметр -Xmx). Не меньше минимального значения.</div>
      </div>
    `,
    `
      <button class="btn" id="modal-cancel">Отмена</button>
      <button class="play-btn primary" id="modal-save-settings">Сохранить</button>
    `
  );

  wireMemorySteppers();

  document.getElementById("modal-cancel")?.addEventListener("click", hideModal);
  document.getElementById("modal-save-settings")?.addEventListener("click", async () => {
    const newNick = document.getElementById("settings-nick").value.trim();
    const newSource = document.getElementById("settings-source").value.trim();
    const newMin = clampMemoryValue(document.getElementById("mem-min-input").value);
    const newMax = clampMemoryValue(document.getElementById("mem-max-input").value);
    if (!newNick) {
      setStatus("Никнейм не может быть пустым.", "error");
      return;
    }
    if (newMin === null || newMax === null) {
      setStatus(`Память: укажите значения в диапазоне ${MEMORY_MIN_MB}–${MEMORY_MAX_MB} MiB.`, "error");
      return;
    }
    if (newMin > newMax) {
      setStatus("Минимальная память не может быть больше максимальной.", "error");
      return;
    }
    try {
      config = await invoke("set_nickname", { nickname: newNick });
      config = await invoke("set_source_url", { url: newSource });
      config = await invoke("set_memory", { minMb: newMin, maxMb: newMax });
      updateUI();
      hideModal(true);
      setStatus(`Настройки сохранены. Память: ${newMin}–${newMax} MiB.`, "ok");
      logLine(`Настройки обновлены (память Java: -Xms ${newMin}M, -Xmx ${newMax}M)`);
      await refreshModpacks();
    } catch (e) {
      setStatus(String(e), "error");
    }
  });
}

/* ---------- Выбор, установка и запуск сборок ---------- */

function playText() {
  return els.playBig.querySelector(".play-big-text");
}

function updatePlayButton() {
  if (busyInstance) {
    els.playBig.disabled = true;
    els.playBig.classList.remove("danger");
    playText().textContent = "ЗАПУСК...";
    return;
  }
  if (runningPackId) {
    // Игра запущена: кнопка становится ЗАКРЫТЬ и убивает процесс.
    els.playBig.disabled = false;
    els.playBig.classList.add("danger");
    playText().textContent = "ЗАКРЫТЬ";
    return;
  }
  els.playBig.classList.remove("danger");
  els.playBig.disabled = !selectedModpack;
  playText().textContent = "ИГРАТЬ";
}

function selectModpack(mp, { silent = false } = {}) {
  selectedModpack = mp;
  els.selectedLabel.textContent = mp ? mp.name : "— ничего не выбрано —";
  updatePlayButton();
  renderModpacks();
  if (mp && !silent) {
    logLine(`Выбрана сборка: ${mp.name}`);
  }
  if (mp) {
    setBackgroundForModpack(mp);
  } else {
    applyBackground(null);
  }
}

function renderModpacks() {
  const list = els.modpackList;
  list.innerHTML = "";

  if (!remoteModpacks.length) {
    const empty = document.createElement("div");
    empty.className = "empty-state";
    empty.innerHTML = `
      <div class="empty-icon"><span class="sun sun-dim"></span></div>
      <div class="empty-title">Нет сборок</div>
      <div class="empty-text">${
        config?.source_url
          ? "В источнике не найдено .mrpack файлов. Проверьте URL или формат манифеста."
          : "Укажите источник в настройках, чтобы загрузить список сборок."
      }</div>
    `;
    list.appendChild(empty);
    return;
  }

  remoteModpacks.forEach((mp, i) => {
    const card = document.createElement("div");
    card.className = "modpack-card";
    if (selectedModpack && mp.id === selectedModpack.id) card.classList.add("selected");
    if (busyInstance) card.classList.add("busy");

    const rec = installedRecordFor(mp.id);
    // Установленной считаем сборку с записью в конфиге ИЛИ с папкой инстанса
    // на диске: запись могла не сохраниться (старая версия, потерянный конфиг),
    // и тогда кнопка вечно оставалась «УСТАНОВИТЬ» у поставленной сборки.
    const installed = !!rec || !!mp.instance_exists;
    const instanceName = rec?.instance_name || sanitizeInstanceName(mp.name, mp.id);
    const metaParts = [
      `<span>${String(i + 1).padStart(2, "0")}</span>`,
      `<span>${escapeHtml(mp.file_name || "")}</span>`,
    ];
    if (mp.size) metaParts.push(`<span>${formatBytes(mp.size)}</span>`);
    if (installed) metaParts.push(`<span class="installed-tag">установлена</span>`);

    const name = document.createElement("div");
    name.className = "modpack-name";
    name.textContent = mp.name;

    const meta = document.createElement("div");
    meta.className = "modpack-meta";
    meta.innerHTML = metaParts.join("");

    // Описание (description.txt из корня .mrpack): в карточке — 4 строки,
    // полный текст по наведению. Пока не получено — блок не показываем.
    const descText = (descCache.get(descKey(mp)) || "").trim();

    const actions = document.createElement("div");
    actions.className = "modpack-card-actions";
    const installBtn = document.createElement("button");
    installBtn.className = "btn btn-small";
    if (installingId === mp.id) {
      installBtn.textContent = "УСТАНОВКА...";
      installBtn.disabled = true;
    } else {
      installBtn.textContent = installed ? "ПЕРЕУСТАНОВИТЬ" : "УСТАНОВИТЬ";
      installBtn.disabled = !!installingId || !!busyInstance;
      installBtn.addEventListener("click", (e) => {
        e.stopPropagation();
        installModpack(mp);
      });
    }
    actions.appendChild(installBtn);

    // Удаление папки сборки — только когда она реально установлена.
    if (installed) {
      const deleteBtn = document.createElement("button");
      deleteBtn.className = "btn btn-small btn-danger";
      if (deletingId === mp.id) {
        deleteBtn.textContent = "УДАЛЕНИЕ...";
        deleteBtn.disabled = true;
      } else {
        deleteBtn.textContent = "УДАЛИТЬ";
        deleteBtn.disabled = !!installingId || !!busyInstance || !!deletingId;
        deleteBtn.addEventListener("click", (e) => {
          e.stopPropagation();
          // Записи в конфиге может не быть (папка осталась от старой версии) —
          // тогда отдаём синтетическую, бэкенд удалит папку по имени инстанса.
          confirmDeleteModpack(mp, rec || { id: mp.id, name: mp.name, instance_name: instanceName });
        });
      }
      actions.appendChild(deleteBtn);
    }

    card.appendChild(name);
    card.appendChild(meta);
    if (descText) {
      const desc = document.createElement("div");
      desc.className = "modpack-desc";
      desc.textContent = descText;
      desc.title = descText; // полный текст по наведению
      card.appendChild(desc);
    }
    card.appendChild(actions);
    card.addEventListener("click", () => {
      if (busyInstance) return;
      if (selectedModpack?.id === mp.id) return;
      selectModpack(mp);
    });
    list.appendChild(card);
  });
}

function formatBytes(bytes) {
  if (!bytes || bytes < 0) return "";
  const units = ["B", "KB", "MB", "GB"];
  let v = bytes;
  let i = 0;
  while (v >= 1024 && i < units.length - 1) { v /= 1024; i++; }
  return `${v.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

/* Подтянуть конфиг с бэкенда.
   Запись об установке пишет бэкенд (install_modpack — сразу, launch_modpack
   при запуске), а фронтенд читает конфиг только один раз при старте. Без
   этой синхронизации карточка после установки оставалась с кнопкой
   «УСТАНОВИТЬ» и без тега «установлена» до перезапуска лаунчера. */
async function syncConfig() {
  try {
    config = await invoke("get_config");
    updateUI();
    return true;
  } catch (e) {
    logLine(`Не удалось обновить конфиг: ${String(e)}`);
    return false;
  }
}

async function refreshModpacks(silent = false) {
  if (!config?.source_url) {
    remoteModpacks = [];
    selectedModpack = null;
    els.selectedLabel.textContent = "— ничего не выбрано —";
    updatePlayButton();
    renderModpacks();
    if (!silent) setStatus("Источник не настроен. Откройте настройки и укажите URL.", "error");
    return;
  }
  if (!silent) {
    setStatus("Проверяю источник сборок...", "");
    logLine("Обновление списка сборок...");
  }
  els.refreshBtn.disabled = true;
  try {
    remoteModpacks = await invoke("list_remote_modpacks");
    // Список должен знать об установках: карточки решают по конфигу,
    // показывать ли «установлена» / «ПЕРЕУСТАНОВИТЬ».
    await syncConfig();
    // Описания подгружаем отдельно и без ожидания: чтение архива —
    // по HTTP Range с кэшем, список показывать не надо дольше.
    loadDescriptions();
    // Сбросить выбор, если выбранная сборка пропала из списка
    if (selectedModpack && !remoteModpacks.some((m) => m.id === selectedModpack.id)) {
      selectedModpack = null;
      els.selectedLabel.textContent = "— ничего не выбрано —";
      applyBackground(null);
    }
    // Автовыбор первой сборки, если ничего не выбрано
    if (!selectedModpack && remoteModpacks.length) {
      selectModpack(remoteModpacks[0], { silent: true });
    } else {
      renderModpacks();
    }
    updatePlayButton();
    if (!silent) {
      setStatus(`Найдено сборок: ${remoteModpacks.length}`, "ok");
      logLine(`Найдено сборок: ${remoteModpacks.length}`);
    }
  } catch (e) {
    if (!silent) setStatus(`Ошибка источника: ${String(e)}`, "error");
    logLine(`Ошибка источника: ${String(e)}`);
    remoteModpacks = [];
    renderModpacks();
    updatePlayButton();
  } finally {
    els.refreshBtn.disabled = false;
  }
}

/* Описания сборок: description.txt из корня архива .mrpack.
   Ленивая подгрузка после обновления списка — бэкенд сам кэширует
   результат (в temp рядом с фоном), поэтому архив читается один раз.
   Ошибка не кэшируется: повторим при следующем обновлении списка. */
async function loadDescriptions() {
  if (DEMO) return;
  for (const mp of remoteModpacks) {
    const url = mp.download_url;
    if (!url || descCache.has(descKey(mp))) continue;
    descCache.set(descKey(mp), ""); // запрос в полёте — не дёргаем повторно
    let text = "";
    try {
      text = ((await invoke("get_modpack_description", { downloadUrl: url })) || "").trim();
    } catch (e) {
      descCache.delete(descKey(mp));
      logLine(`Описание «${mp.name}» не получено: ${String(e)}`);
      continue;
    }
    descCache.set(descKey(mp), text);
    if (text) renderModpacks();
  }
}

/* Установка выбранной сборки через кнопку на карточке:
   скачивание, установка Minecraft+модов, фон и проверка
   целостности. Прогресс приходит событием install-status. */
async function installModpack(mp) {
  if (installingId || busyInstance) return;
  installingId = mp.id;
  renderModpacks();
  setSideTask(`Установка: ${mp.name}`);
  setStatus(`Установка ${mp.name}...`, "");
  logLine(`Установка: ${mp.name}`);

  try {
    await invoke("install_modpack", { modpack: mp });
    // Дальше события install-status управляют состоянием.
  } catch (e) {
    installingId = null;
    renderModpacks();
    setSideTask("Ошибка");
    setStatus(`Ошибка установки: ${String(e)}`, "error");
    logLine(`Ошибка установки: ${String(e)}`);
  }
}

/* Удаление сборки: подтверждение в модалке, затем remove_modpack —
   бэкенд сносит папку инстанса и запись из конфига. */
function confirmDeleteModpack(mp, rec) {
  if (installingId || busyInstance || deletingId) return;
  showModal(
    "Удалить сборку",
    `
      <p>Папка сборки <b>«${escapeHtml(mp.name)}»</b> (<code>${escapeHtml(rec.instance_name)}</code>) будет удалена с диска вместе с Minecraft, модами и сохранениями.</p>
      <p>Действие необратимо. Вернуть сборку можно кнопкой «ПЕРЕУСТАНОВИТЬ».</p>
    `,
    `
      <button class="btn" id="modal-cancel">Отмена</button>
      <button class="btn btn-danger" id="modal-confirm-delete">УДАЛИТЬ</button>
    `
  );

  document.getElementById("modal-cancel")?.addEventListener("click", hideModal);
  document.getElementById("modal-confirm-delete")?.addEventListener("click", async (e) => {
    const btn = e.currentTarget;
    btn.disabled = true;
    btn.textContent = "УДАЛЕНИЕ...";
    deletingId = mp.id;
    renderModpacks();
    try {
      await invoke("remove_modpack", { modpack: mp });
      config.installed = (config.installed || []).filter((r) => r.id !== mp.id);
      // Папки больше нет — правим локальное зеркало, чтобы карточка сразу
      // показала «УСТАНОВИТЬ» (бэкенд подтвердит при следующем обновлении).
      mp.instance_exists = false;
      setStatus(`Сборка «${mp.name}» удалена с диска`, "ok");
      logLine(`Удалена сборка: ${mp.name} (папка ${rec.instance_name})`);
    } catch (err) {
      setStatus(`Ошибка удаления: ${String(err)}`, "error");
      logLine(`Ошибка удаления: ${String(err)}`);
    } finally {
      deletingId = null;
      hideModal(true);
      renderModpacks();
      updatePlayButton();
    }
  });
}

async function launchModpack(mp) {
  if (busyInstance || runningPackId) return;
  if (!config?.nickname) {
    openNicknameModal(true);
    return;
  }
  busyInstance = mp.id;
  updatePlayButton();
  renderModpacks();
  setSideTask(`Запуск: ${mp.name}`);
  setStatus(`Запуск ${mp.name}...`, "");
  logLine(`Запуск: ${mp.name}`);

  try {
    await invoke("launch_modpack", { modpack: mp });
    upsertInstalledRecord(mp);
  } catch (e) {
    busyInstance = null;
    updatePlayButton();
    renderModpacks();
    setSideTask("Ошибка");
    setStatus(`Ошибка запуска: ${String(e)}`, "error");
    logLine(`Ошибка запуска: ${String(e)}`);
  }
}

/* ЗАКРЫТЬ: убить запущенный процесс игры. */
async function killRunningGame() {
  if (!runningPackId) return;
  const rec = installedRecordFor(runningPackId);
  const instanceName = rec?.instance_name || (selectedModpack?.id === runningPackId ? sanitizeInstanceName(selectedModpack.name, selectedModpack.id) : null);
  if (!instanceName) {
    setStatus("Не найдено имя инстанса запущенной сборки.", "error");
    return;
  }
  els.playBig.disabled = true;
  setStatus("Закрываю игру...", "");
  logLine(`ЗАКРЫТЬ: kill_instance ${instanceName}`);
  try {
    await invoke("kill_instance", { instanceName });
    // Событие launch-status (stopped) вернёт кнопку в ИГРАТЬ.
  } catch (e) {
    els.playBig.disabled = false;
    setStatus(`Не удалось закрыть игру: ${String(e)}`, "error");
    logLine(`Ошибка закрытия: ${String(e)}`);
  }
}

/* ---------- События ---------- */

function setupEventListeners() {
  els.modalOverlay.addEventListener("click", (e) => {
    if (e.target === els.modalOverlay) hideModal();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && !els.modalOverlay.classList.contains("hidden")) hideModal();
  });

  // Большая кнопка: ИГРАТЬ запускает выбранную сборку,
  // ЗАКРЫТЬ убивает запущенный процесс игры.
  els.playBig.addEventListener("click", () => {
    if (runningPackId) {
      killRunningGame();
      return;
    }
    if (!selectedModpack) {
      setStatus("Сначала выберите сборку в списке слева.", "error");
      return;
    }
    launchModpack(selectedModpack);
  });

  listen("launch-status", (event) => {
    const p = event.payload || {};
    const stage = p.stage || "";
    const msg = p.message || "";
    if (msg) logLine(`[${stage}] ${msg}`);
    if (stage) setSideTask(msg || stage);

    if (stage === "error" || stage === "stopped") {
      busyInstance = null;
      runningPackId = null;
      updatePlayButton();
      renderModpacks();
      if (stage === "error") setStatus(msg, "error");
      else setStatus(msg || "Игра закрыта.", "ok");
      if (stage === "stopped") setSideTask("Ожидание");
    } else if (stage === "running") {
      // Игра запущена и работает: кнопка становится ЗАКРЫТЬ.
      runningPackId = busyInstance || runningPackId;
      busyInstance = null;
      updatePlayButton();
      renderModpacks();
      setStatus("Игра запущена. Кнопка ЗАКРЫТЬ завершит процесс.", "ok");
    } else {
      setStatus(msg, "");
    }
  });

  // Отдельный поток событий для установки через карточки.
  listen("install-status", async (event) => {
    const p = event.payload || {};
    const stage = p.stage || "";
    const msg = p.message || "";
    const packId = idForInstanceName(p.instance);
    if (msg) logLine(`[install] ${msg}`);

    if (stage === "done") {
      // installingId надёжнее packId: тот ищет запись в конфиге, которого
      // в этой сессии ещё нет (бэкенд пишет его сам, но фронтенд не читал).
      const doneId = installingId || packId;
      installingId = null;
      setSideTask("Ожидание");
      setStatus("Сборка установлена. Фон обновлён, файлы проверены.", "ok");
      logLine("Установка завершена (файлы SHA1-верифицированы).");
      // Бэкенд уже записал сборку как установленную — подтягиваем конфиг,
      // иначе карточка останется с кнопкой «УСТАНОВИТЬ» до перезапуска.
      await syncConfig();
      // Фон мог появиться только что — сбрасываем кэш и перезагружаем фон.
      if (doneId) bgCache.delete(doneId);
      if (selectedModpack && (!doneId || selectedModpack.id === doneId)) {
        setBackgroundForModpack(selectedModpack);
      }
      renderModpacks();
    } else if (stage === "error") {
      installingId = null;
      setSideTask("Ошибка");
      setStatus(`Ошибка установки: ${msg}`, "error");
      // Запись в конфиг бэкенд делает до установки — обновляем зеркало,
      // чтобы карточка показывала «ПЕРЕУСТАНОВИТЬ», а не «УСТАНОВИТЬ».
      await syncConfig();
      renderModpacks();
    } else {
      // preparing / downloading / installing / verifying
      if (p.progress != null) {
        const pct = Math.round(p.progress * 100);
        setStatus(`Установка: ${msg} (${pct}%)`, "");
      } else {
        setStatus(`Установка: ${msg}`, "");
      }
      setSideTask(msg || stage);
    }
  });

  listen("game-log", (event) => {
    const p = event.payload || {};
    const line = p.line || "";
    if (!line) return;
    if (/ERROR|WARN|Exception|Failed/i.test(line)) {
      logLine(line.slice(0, 300));
    }
  });
}

function startPolling() {
  if (pollTimer) clearInterval(pollTimer);
  const secs = Math.max(30, Number(config?.poll_interval_secs || 60));
  pollTimer = setInterval(() => {
    refreshModpacks(true).catch(() => {});
  }, secs * 1000);
}

/* ---------- Демо-режим (?demo в адресе, вне Tauri) ---------- */

function applyDemoData() {
  config = {
    nickname: "Niko",
    source_url: "https://example.com/modpacks/",
    poll_interval_secs: 60,
    min_memory_mb: 512,
    max_memory_mb: 12288,
    // Одна сборка "установлена" — чтобы в демо были видны тег,
    // кнопка ПЕРЕУСТАНОВИТЬ и кнопка УДАЛИТЬ.
    installed: [
      {
        id: "demo-1",
        name: "WM: Refuge of the Machine",
        instance_name: "WM_Refuge_of_the_Machine-demo-1",
        download_url: "",
        file_name: "wm_refuge_v1.2.mrpack",
        installed_at: new Date().toISOString(),
        remote_marker: null,
      },
    ],
  };
  remoteModpacks = [
    { id: "demo-1", name: "WM: Refuge of the Machine", file_name: "wm_refuge_v1.2.mrpack", size: 214 * 1024 * 1024, download_url: "" },
    { id: "demo-2", name: "Solstice: Barrens Edition", file_name: "solstice_barrens_v0.9.mrpack", size: 156 * 1024 * 1024, download_url: "" },
    { id: "demo-3", name: "The Tower — Ascent", file_name: "tower_ascent_v2.0.mrpack", size: 342 * 1024 * 1024, download_url: "" },
  ];

  // Демо-описания: в браузере (index.html?demo) так видно, как карточка
  // выглядит с description.txt из корня архива.
  descCache.set("demo-1", "Пустошь вокруг Машины затихла, но сама Мachine не спит.\nСоберите ядро, верните свет в шестерёнки и узнайте, почему Ветер сменил маршрут.\nПрохождение: ~15 часов, средняя сложность.");
  descCache.set("demo-2", "Летнее издание: пустынные каньоны, новые боссы и переработанная магия солнца.\nТребует свежего сохранения — старые миры не совместимы.");
  descCache.set("demo-3", "Вертикальный набег на башню: 40 этажей, каждый — отдельный биом.\nКооператив до 4 игроков, генерация уровня при каждом подъёме.");
}

/* ---------- Старт ---------- */

async function init() {
  setupEventListeners();

  els.refreshBtn.addEventListener("click", () => refreshModpacks(false));
  els.settingsBtn.addEventListener("click", openSettingsModal);

  if (DEMO) {
    applyDemoData();
    updateUI();
    renderModpacks();
    selectModpack(remoteModpacks[0], { silent: true });
    updatePlayButton();
    logLine("Демо-режим: данные не настоящие. Запустите через Tauri для реальной работы.");
    return;
  }

  try {
    config = await invoke("get_config");
  } catch (e) {
    setStatus(`Ошибка загрузки конфига: ${String(e)}`, "error");
    config = { nickname: null, source_url: "", poll_interval_secs: 60, min_memory_mb: 512, max_memory_mb: 4096, installed: [] };
  }

  // Панель "СТАТУС" (ник/источник/задача/лог) — только в dev-сборке.
  // В release панель скрывается, центр остаётся свободным для фона.
  try {
    const dev = await invoke("is_dev_build");
    if (!dev) els.layout.classList.add("no-side");
  } catch {
    // Команда недоступна (старый бэкенд) — считаем релизом и скрываем панель.
    els.layout.classList.add("no-side");
  }

  // Восстановить состояние после перезапуска лаунчера: что запущено,
  // что устанавливается. Имена инстансов сопоставляются с id сборок.
  try {
    const st = await invoke("launcher_state");
    for (const name of st.installing || []) {
      const id = idForInstanceName(name);
      if (id) { installingId = id; break; }
    }
    for (const name of st.running || []) {
      const id = idForInstanceName(name);
      if (id) { runningPackId = id; break; }
    }
  } catch {
    // Старый бэкенд без launcher_state — просто пропускаем.
  }

  updateUI();
  renderModpacks();
  updatePlayButton();

  if (!config.nickname) {
    openNicknameModal(true);
  } else {
    await refreshModpacks(false);
  }

  startPolling();
  logLine("RaveLauncher готов. Мир существует, пока ты смотришь на него.");
}

init().catch((e) => {
  setStatus(`Ошибка инициализации: ${String(e)}`, "error");
});
