/* ============================================================
   RaveLauncher — The World Machine edition
   Логика 1:1 с оригиналом: все invoke-команды и события Tauri
   сохранены. Изменения: выбор сборки кликом + большая кнопка
   "ИГРАТЬ" снизу + фоновая картинка под выбранную сборку
   (команда get_modpack_background, фолбэк — ./background.png).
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

const els = {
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
let busyInstance = null;
let pollTimer = null;
let selectedModpack = null;
const bgCache = new Map(); // id модпака -> data:image/png;base64,...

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

function logLine(line) {
  const ts = new Date().toLocaleTimeString();
  const prev = els.logOutput.textContent;
  const next = (prev ? prev + "\n" : "") + `[${ts}] ${line}`;
  const lines = next.split("\n");
  els.logOutput.textContent = lines.slice(-200).join("\n");
  els.logOutput.scrollTop = els.logOutput.scrollHeight;
}

function updateUI() {
  const nick = config?.nickname || "";
  els.nicknameDisplay.textContent = nick ? nick : "Ник не задан";
  els.sideNick.textContent = nick || "—";

  const src = config?.source_url || "";
  els.sideSource.textContent = src || "—";
  els.sourceLabel.textContent = src ? src : "Источник не настроен";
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

function openSettingsModal() {
  const src = config?.source_url || "";
  const nick = config?.nickname || "";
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
    `,
    `
      <button class="btn" id="modal-cancel">Отмена</button>
      <button class="play-btn primary" id="modal-save-settings">Сохранить</button>
    `
  );

  document.getElementById("modal-cancel")?.addEventListener("click", hideModal);
  document.getElementById("modal-save-settings")?.addEventListener("click", async () => {
    const newNick = document.getElementById("settings-nick").value.trim();
    const newSource = document.getElementById("settings-source").value.trim();
    if (!newNick) {
      setStatus("Никнейм не может быть пустым.", "error");
      return;
    }
    try {
      config = await invoke("set_nickname", { nickname: newNick });
      config = await invoke("set_source_url", { url: newSource });
      updateUI();
      hideModal(true);
      setStatus("Настройки сохранены.", "ok");
      logLine("Настройки обновлены");
      await refreshModpacks();
    } catch (e) {
      setStatus(String(e), "error");
    }
  });
}

/* ---------- Выбор и запуск сборок ---------- */

function updatePlayButton() {
  if (busyInstance) {
    els.playBig.disabled = true;
    els.playBig.querySelector(".play-big-text").textContent = "ЗАПУСК...";
    return;
  }
  els.playBig.disabled = !selectedModpack;
  els.playBig.querySelector(".play-big-text").textContent = "ИГРАТЬ";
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

    const metaParts = [`<span>${String(i + 1).padStart(2, "0")}</span>`, `<span>${escapeHtml(mp.file_name || "")}</span>`];
    if (mp.size) metaParts.push(`<span>${formatBytes(mp.size)}</span>`);

    const name = document.createElement("div");
    name.className = "modpack-name";
    name.textContent = mp.name;

    const meta = document.createElement("div");
    meta.className = "modpack-meta";
    meta.innerHTML = metaParts.join("");

    card.appendChild(name);
    card.appendChild(meta);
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

async function launchModpack(mp) {
  if (busyInstance) return;
  if (!config?.nickname) {
    openNicknameModal(true);
    return;
  }
  busyInstance = mp.id;
  updatePlayButton();
  renderModpacks();
  els.sideTask.textContent = `Запуск: ${mp.name}`;
  setStatus(`Запуск ${mp.name}...`, "");
  logLine(`Запуск: ${mp.name}`);

  try {
    await invoke("launch_modpack", { modpack: mp });
  } catch (e) {
    busyInstance = null;
    updatePlayButton();
    renderModpacks();
    els.sideTask.textContent = "Ошибка";
    setStatus(`Ошибка запуска: ${String(e)}`, "error");
    logLine(`Ошибка запуска: ${String(e)}`);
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

  // Большая кнопка "ИГРАТЬ" запускает выбранную сборку
  els.playBig.addEventListener("click", () => {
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
    if (stage) els.sideTask.textContent = msg || stage;

    if (stage === "error" || stage === "stopped") {
      busyInstance = null;
      updatePlayButton();
      renderModpacks();
      if (stage === "error") setStatus(msg, "error");
      else setStatus(msg || "Игра закрыта.", "ok");
      if (stage === "stopped") els.sideTask.textContent = "Ожидание";
    } else {
      setStatus(msg, "");
      if (stage === "running") {
        // Игра запущена и работает: оставляем кнопку заблокированной,
        // но с понятным текстом до выхода из игры.
        els.playBig.querySelector(".play-big-text").textContent = "В ИГРЕ...";
      }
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
    installed: [],
  };
  remoteModpacks = [
    { id: "demo-1", name: "WM: Refuge of the Machine", file_name: "wm_refuge_v1.2.mrpack", size: 214 * 1024 * 1024, download_url: "" },
    { id: "demo-2", name: "Solstice: Barrens Edition", file_name: "solstice_barrens_v0.9.mrpack", size: 156 * 1024 * 1024, download_url: "" },
    { id: "demo-3", name: "The Tower — Ascent", file_name: "tower_ascent_v2.0.mrpack", size: 342 * 1024 * 1024, download_url: "" },
  ];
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
    config = { nickname: null, source_url: "", poll_interval_secs: 60, installed: [] };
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
