const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const els = {
  nicknameDisplay: document.getElementById("nickname-display"),
  sideNick: document.getElementById("side-nick"),
  sideSource: document.getElementById("side-source"),
  sideTask: document.getElementById("side-task"),
  sourceLabel: document.getElementById("source-label"),
  statusBar: document.getElementById("status-bar"),
  modpackList: document.getElementById("modpack-list"),
  emptyState: document.getElementById("empty-state"),
  logOutput: document.getElementById("log-output"),
  refreshBtn: document.getElementById("refresh-btn"),
  settingsBtn: document.getElementById("settings-btn"),
  modalOverlay: document.getElementById("modal-overlay"),
  modalTitle: document.getElementById("modal-title"),
  modalBody: document.getElementById("modal-body"),
  modalActions: document.getElementById("modal-actions"),
};

let config = null;
let remoteModpacks = [];
let busyInstance = null;
let pollTimer = null;

function escapeHtml(s) {
  return String(s)
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;");
}

function setStatus(message, type = "") {
  if (!message) {
    els.statusBar.classList.add("hidden");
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
  // Keep last ~200 lines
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
        <label for="settings-source">Источник модпаков (URL или путь)</label>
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

function renderModpacks() {
  const list = els.modpackList;
  list.innerHTML = "";

  if (!remoteModpacks.length) {
    const empty = document.createElement("div");
    empty.className = "empty-state";
    empty.innerHTML = `
      <div class="empty-icon">◇</div>
      <div class="empty-title">Нет модпаков</div>
      <div class="empty-text">${
        config?.source_url
          ? "В источнике не найдено .mrpack файлов. Проверьте URL или формат манифеста."
          : "Укажите источник в настройках, чтобы загрузить список модпаков."
      }</div>
    `;
    list.appendChild(empty);
    return;
  }

  for (const mp of remoteModpacks) {
    const card = document.createElement("div");
    card.className = "modpack-card";

    const info = document.createElement("div");
    const metaParts = [`<span>${escapeHtml(mp.file_name || "")}</span>`];
    if (mp.size) metaParts.push(`<span>${formatBytes(mp.size)}</span>`);
    info.innerHTML = `
      <div class="modpack-name">${escapeHtml(mp.name)}</div>
      <div class="modpack-meta">${metaParts.join("")}</div>
    `;

    const btn = document.createElement("button");
    btn.className = "play-btn primary";
    btn.textContent = busyInstance ? "Занято..." : "Играть";
    btn.disabled = !!busyInstance;
    btn.addEventListener("click", () => launchModpack(mp));

    card.appendChild(info);
    card.appendChild(btn);
    list.appendChild(card);

    // Apply mrpack background.png if cached
    invoke("get_modpack_background", { downloadUrl: mp.download_url })
      .then((bg) => {
        if (bg) {
          card.classList.add("has-bg");
          card.style.backgroundImage = `url("${bg}")`;
        }
      })
      .catch(() => {});

  }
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
    renderModpacks();
    if (!silent) setStatus("Источник не настроен. Откройте настройки и укажите URL.", "error");
    return;
  }
  if (!silent) {
    setStatus("Проверяю источник модпаков...", "");
    logLine("Обновление списка модпаков...");
  }
  els.refreshBtn.disabled = true;
  try {
    remoteModpacks = await invoke("list_remote_modpacks");
    renderModpacks();
    if (!silent) {
      setStatus(`Найдено модпаков: ${remoteModpacks.length}`, "ok");
      logLine(`Найдено модпаков: ${remoteModpacks.length}`);
    } else {
      // In silent mode only update status if it was a neutral "checking" message; keep it quiet.
    }
  } catch (e) {
    if (!silent) setStatus(`Ошибка источника: ${String(e)}`, "error");
    logLine(`Ошибка источника: ${String(e)}`);
    remoteModpacks = [];
    renderModpacks();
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
  renderModpacks();
  els.sideTask.textContent = `Запуск: ${mp.name}`;
  setStatus(`Запуск ${mp.name}...`, "");
  logLine(`Запуск: ${mp.name}`);

  try {
    await invoke("launch_modpack", { modpack: mp });
  } catch (e) {
    busyInstance = null;
    renderModpacks();
    els.sideTask.textContent = "Ошибка";
    setStatus(`Ошибка запуска: ${String(e)}`, "error");
    logLine(`Ошибка запуска: ${String(e)}`);
  }
}

function setupEventListeners() {
  els.modalOverlay.addEventListener("click", (e) => {
    if (e.target === els.modalOverlay) hideModal();
  });
  document.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && !els.modalOverlay.classList.contains("hidden")) hideModal();
  });

  listen("launch-status", (event) => {
    const p = event.payload || {};
    const stage = p.stage || "";
    const msg = p.message || "";
    if (msg) logLine(`[${stage}] ${msg}`);
    if (stage) els.sideTask.textContent = msg || stage;

    if (stage === "error" || stage === "stopped") {
      busyInstance = null;
      renderModpacks();
      if (stage === "error") setStatus(msg, "error");
      else setStatus(msg || "Игра закрыта.", "ok");
      if (stage === "stopped") els.sideTask.textContent = "Ожидание";
    } else {
      setStatus(msg, "");
    }
  });

  listen("game-log", (event) => {
    const p = event.payload || {};
    const line = p.line || "";
    if (!line) return;
    // Avoid flooding UI log with every MC line; show only important ones.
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

async function init() {
  setupEventListeners();

  els.refreshBtn.addEventListener("click", () => refreshModpacks(false));
  els.settingsBtn.addEventListener("click", openSettingsModal);

  try {
    config = await invoke("get_config");
  } catch (e) {
    setStatus(`Ошибка загрузки конфига: ${String(e)}`, "error");
    config = { nickname: null, source_url: "", poll_interval_secs: 60, installed: [] };
  }

  updateUI();
  renderModpacks();

  if (!config.nickname) {
    openNicknameModal(true);
  } else {
    await refreshModpacks(false);
  }

  startPolling();
  logLine("RaveLauncher готов");
}

init().catch((e) => {
  setStatus(`Ошибка инициализации: ${String(e)}`, "error");
});
