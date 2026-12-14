const el = (id) => document.getElementById(id);
let apiToken = "";
let reloadScheduled = false;
// 版本由後端送出 index.html 時填入（Cargo 版本＋部署 build 號）；後端換版後重新整理。
const FRONTEND_VERSION =
  document.querySelector('meta[name="clitalk-frontend-version"]')?.getAttribute("content") || "";
let streamJsonEnabled = false;

function scheduleAppReload(reason) {
  if (reloadScheduled) return;
  reloadScheduled = true;
  setConnection(reason || t("status.reload"), "bad");
  try {
    sessionStorage.setItem("clitalk:restartToast", "1");
  } catch {}
  setTimeout(() => window.location.reload(), 250);
}

let frontendVersionReloadArmed = true;
async function fetchServedFrontendVersion() {
  const cb = `cb=${Date.now()}`;
  try {
    const res = await fetch(`/?${cb}`, { cache: "no-store" });
    if (res.ok) {
      const html = await res.text();
      const m = html.match(/name="clitalk-frontend-version"[^>]*content="([^"]*)"/);
      if (m && m[1]) return m[1];
    }
  } catch {
  }
  return null;
}
async function checkFrontendVersion() {
  if (reloadScheduled || !frontendVersionReloadArmed) return;
  const served = await fetchServedFrontendVersion();
  if (served && FRONTEND_VERSION && served !== FRONTEND_VERSION) {
    frontendVersionReloadArmed = false;
    scheduleAppReload("前端已更新");
  }
}

// 403 時排程重整以重新取得授權 cookie；回傳 false＝無法就地補救。
async function refreshApiToken(options = {}) {
  if (options.reloadOnChange) scheduleAppReload();
  return false;
}

async function apiFetch(url, options = {}) {
  const request = () => {
    const headers = Object.assign({}, options.headers || {});
    if (apiToken) headers["x-clitalk-token"] = apiToken;
    return fetch(url, Object.assign({}, options, { headers }));
  };
  let response = await request();
  if (response.status !== 403 || options._retriedAfterTokenRefresh) return response;
  if (!(await refreshApiToken({ reloadOnChange: true }))) return response;
  response = await apiFetch(url, Object.assign({}, options, { _retriedAfterTokenRefresh: true }));
  if (response.status !== 403) setConnection(t("status.connected"), "ok");
  return response;
}

const statusEl = el("status");
const statusDot = el("statusDot");
const statusText = el("statusText");
const quotaPill = el("quotaPill");
const bottomDot = el("bottomDot");
const bottomStatus = el("bottomStatus");
const eventsEl = el("events");
const taskListEl = el("taskList");
const agentPillsEl = el("agentPills");
const scrollBottom = el("scrollBottom");
const form = el("composer");
const input = el("message");
const queueList = el("queueList");
const sendButton = el("sendButton");
const attachmentList = el("attachmentList");
const attachmentInput = el("attachmentInput");
const attachmentButton = el("attachmentButton");
const replyPreview = el("replyPreview");
const health = el("health");
const refresh = el("refresh");
const permissionPolicy = el("permissionPolicy");
const searchButton = el("searchButton");
const terminalButton = el("terminalButton");
const termFontSizeBtn = el("termFontSizeBtn");
const statsButton = el("statsButton");
const scheduleButton = el("scheduleButton");
const toolsButton = el("toolsButton");
const databaseButton = ensureTopbarDatabaseButton();
const semanticButton = el("semanticButton");
const themeButton = el("themeButton");
const settingsButton = el("settingsButton");
const mobileButlers = el("mobileButlers");
const agentbar = el("agentbar");
const taskArchivedToggle = el("taskArchivedToggle");
const addTask = el("addTask");
removeNoisyTopbarButtons();
const genericModal = el("genericModal");
const genericModalTitle = el("genericModalTitle");
const genericModalBody = el("genericModalBody");
const genericModalClose = el("genericModalClose");
const toastRoot = el("toastRoot");

let ws;
let lastCardDragEndAt = 0;
const QUEUED_COMPOSER_KEY = "clitalk-rust.queuedComposer";
let state = {
  sessions: [],
  tasks: [],
  schedules: [],
  butlers: [],
  systemSubsystems: [],
  discordSettings: {},
  tools: [],
  agentTools: [],
  sessionModels: {},
  providerUsage: null,
  events: [],
  agentEvents: [],
  liveStatuses: {},
  uiRequests: [],
  activeSessionId: null,
  showArchivedTasks: false,
  sendingBySession: {},
  queuedComposerBySession: loadQueuedComposerDrafts(),
  replyTargetBySession: {},
  composerAttachments: [],
  streamRenderKey: null,
  renderedEventKeys: new Set(),
  typewriters: {},
  modalCleanup: null,
  centralStream: null,
  activitySessions: [],
  principalByIdentity: {},
  activityLastSeenMs: {},
  activityFresh: new Set(),
  activityPollTimer: null,
  transcriptLoadedFor: null,
  ownerViewableBySession: {},
  dataDir: null,
};

const ACTIVE_SESSION_KEY = "clitalk-rust.activeSessionId";
const SYSTEM_BUTLER_ID = "butler_default";
const DISCORD_SUBSYSTEM_BUTLER_ID = "butler_dd";
const COMPOSER_SEND_MODE_KEY = "clitalk-rust.composerSendMode";
const LOCALE_KEY = "clitalk-rust.locale";
const THEME_KEY = "clitalk-rust.theme";
const TERM_FONT_SIZE_KEY = "clitalk-rust.termFontSize";
const MESSAGE_FONT_SIZE_KEY = "clitalk:messageFontSize";
const TERM_FONT_SIZES = [11, 12, 13, 14, 16, 18];
const MAX_ATTACHMENT_BYTES = 2 * 1024 * 1024;
const MAX_ATTACHMENT_TOTAL_BYTES = 6 * 1024 * 1024;
const MAX_TEXT_ATTACHMENT_CHARS = 120000;
const SUPPORTED_LOCALES = window.CLItalkI18N.SUPPORTED_LOCALES;
const I18N = window.CLItalkI18N.I18N;

function ensureTopbarDatabaseButton() {
  const existing = el("databaseButton");
  if (existing) return existing;
  const tools = el("toolsButton");
  const button = document.createElement("button");
  button.id = "databaseButton";
  button.className = "toolbar-btn";
  button.type = "button";
  button.textContent = "資料庫";
  tools?.insertAdjacentElement("afterend", button);
  return button;
}

function removeNoisyTopbarButtons() {
  ["searchButton", "statsButton", "semanticButton", "health", "refresh", "terminalButton"].forEach((id) => {
    el(id)?.remove();
  });
}

function saveStringArray(key, values) {
  try {
    localStorage.setItem(key, JSON.stringify(Array.from(new Set(values.filter(Boolean)))));
  } catch {
  }
}

function saveStoredString(key, value) {
  try {
    if (value) localStorage.setItem(key, value);
    else localStorage.removeItem(key);
  } catch {
  }
}

function loadQueuedComposerDrafts() {
  try {
    const raw = localStorage.getItem(QUEUED_COMPOSER_KEY);
    const parsed = raw ? JSON.parse(raw) : {};
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return {};
    return Object.fromEntries(
      Object.entries(parsed)
        .map(([key, drafts]) => [key, normalizeQueuedDrafts(drafts)])
        .filter(([, drafts]) => drafts.length > 0)
    );
  } catch {
    return {};
  }
}

function saveQueuedComposerDrafts() {
  try {
    const entries = Object.entries(state.queuedComposerBySession || {}).filter(([, drafts]) => {
      return normalizeQueuedDrafts(drafts).length > 0;
    });
    if (!entries.length) {
      localStorage.removeItem(QUEUED_COMPOSER_KEY);
      return;
    }
    localStorage.setItem(QUEUED_COMPOSER_KEY, JSON.stringify(Object.fromEntries(entries)));
  } catch {
  }
}

function normalizeQueuedDrafts(drafts) {
  const list = Array.isArray(drafts) ? drafts : drafts ? [drafts] : [];
  return list
    .filter((draft) => draft && typeof draft === "object")
    .map((draft) => ({
      baseText: String(draft.baseText || ""),
      attachments: Array.isArray(draft.attachments) ? draft.attachments.filter(Boolean) : [],
      replyTarget: draft.replyTarget || null,
    }))
    .filter((draft) => draft.baseText.trim() || draft.attachments.length > 0 || draft.replyTarget);
}

// 把目前 active 的 session id 寫進 localStorage，供下次開啟時還原。
function persistActiveSelection() {
  saveStoredString(ACTIVE_SESSION_KEY, state.activeSessionId || null);
}

// 把對應 session 卡捲到可視範圍（於 requestAnimationFrame 延後查找，失敗不丟例外）。
function scrollSessionCardIntoView(sessionId) {
  if (!sessionId) return;
  requestAnimationFrame(() => {
    try {
      const selector = `[data-session-id="${
        window.CSS && CSS.escape ? CSS.escape(sessionId) : sessionId
      }"]`;
      const card = document.querySelector(selector);
      if (card && typeof card.scrollIntoView === "function") {
        card.scrollIntoView({ block: "center" });
      }
    } catch {
    }
  });
}

function currentLocale() {
  try {
    const stored = localStorage.getItem(LOCALE_KEY);
    if (SUPPORTED_LOCALES.some((locale) => locale.value === stored)) return stored;
  } catch {
  }
  return "zh-TW";
}

function setLocale(locale) {
  const next = SUPPORTED_LOCALES.some((item) => item.value === locale) ? locale : "zh-TW";
  try {
    localStorage.setItem(LOCALE_KEY, next);
  } catch {
  }
  return next;
}

function t(key, vars = {}) {
  const messages = I18N[currentLocale()] || I18N["zh-TW"];
  const fallback = I18N["zh-TW"][key] || key;
  const template = messages[key] || fallback;
  return template.replace(/\{(\w+)\}/g, (_, name) => (vars[name] == null ? "" : String(vars[name])));
}

function setNodeText(node, text) {
  if (node) node.textContent = text;
}

function applyI18n() {
  const locale = currentLocale();
  document.documentElement.lang = locale === "zh-TW" ? "zh-Hant" : "en";
  document.title = t("app.title");
  const statusClass = statusDot.classList.contains("ok") ? "ok" : statusDot.classList.contains("bad") ? "bad" : "pending";
  const statusKey = statusClass === "ok" ? "status.connected" : statusClass === "bad" ? "status.reconnecting" : "status.connecting";
  setConnection(t(statusKey), statusClass);
  setNodeText(mobileButlers, t("tasks.title"));
  mobileButlers?.setAttribute("aria-label", t("tasks.title"));
  setNodeText(searchButton, t("topbar.search"));
  setNodeText(terminalButton, t("topbar.terminal"));
  renderTermFontSizeBtn();
  setNodeText(statsButton, t("topbar.stats"));
  setNodeText(scheduleButton, t("topbar.schedule"));
  setNodeText(toolsButton, t("topbar.tools"));
  setNodeText(databaseButton, t("topbar.database"));
  setNodeText(semanticButton, t("topbar.semantic"));
  setNodeText(health, t("topbar.health"));
  setNodeText(refresh, t("topbar.refresh"));
  setNodeText(settingsButton, t("topbar.settings"));
  setNodeText(document.querySelector(".ledger-section .agentbar-head h2"), t("tasks.title"));
  setNodeText(addTask, t("common.add"));
  setNodeText(taskArchivedToggle, t("common.archived"));
  setNodeText(el("taskEmpty"), t("tasks.empty"));
  attachmentButton?.setAttribute("title", t("composer.attach"));
  renderPermissionPolicy({ mode: permissionPolicy.dataset.mode || "auto" });
  applyTheme(document.documentElement.dataset.theme || "light");
  renderQuotaPill();
  updateComposerBusy();
}

function applyTheme(theme) {
  const mode = theme === "dark" ? "dark" : "light";
  document.documentElement.dataset.theme = mode;
  themeButton.textContent = t(mode === "dark" ? "theme.dark" : "theme.light");
  try {
    localStorage.setItem(THEME_KEY, mode);
  } catch {
  }
}

function initTheme() {
  let stored = "light";
  try {
    stored = localStorage.getItem(THEME_KEY) || "light";
  } catch {
    stored = "light";
  }
  applyTheme(stored);
}

function applyChatDisplayMode() {
  eventsEl.classList.add("terminal-mode");
  document.body.classList.add("chat-terminal");
  eventsEl.innerHTML = "";
  state.renderedEventKeys = new Set();
  setupCentralStream();
  renderStream({ reset: true });
  if (typeof updateComposerBusy === "function") updateComposerBusy();
}

function initChatDisplayMode() {
  applyChatDisplayMode();
}

function runModalCleanup() {
  if (typeof state.modalCleanup === "function") {
    const cleanup = state.modalCleanup;
    state.modalCleanup = null;
    cleanup();
  }
}

function showModal(title, content) {
  runModalCleanup();
  genericModal.querySelectorAll(".modal-scroll-overlay").forEach(node => node.remove());
  genericModalTitle.textContent = title;
  genericModalBody.innerHTML = "";
  if (typeof content === "string") {
    genericModalBody.innerHTML = content;
  } else if (content) {
    genericModalBody.append(content);
  }
  genericModal.hidden = false;
  focusFirstModalControl(genericModal);
}

function closeModal() {
  runModalCleanup();
  genericModal.querySelectorAll(".modal-scroll-overlay").forEach(node => node.remove());
  genericModal.hidden = true;
  genericModalBody.innerHTML = "";
}

function focusFirstModalControl(modal) {
  const first = getFocusable(modal)[0];
  (first || modal.querySelector('[role="dialog"]') || modal).focus?.();
}

function getFocusable(root) {
  return Array.from(
    root.querySelectorAll(
      'button:not([disabled]), input:not([disabled]), select:not([disabled]), textarea:not([disabled]), a[href], [tabindex]:not([tabindex="-1"])'
    )
  ).filter((node) => node.offsetParent !== null);
}

function trapModalTab(event, modal) {
  if (event.key !== "Tab" || modal.hidden) return false;
  const focusable = getFocusable(modal);
  if (!focusable.length) return false;
  const first = focusable[0];
  const last = focusable[focusable.length - 1];
  if (event.shiftKey && document.activeElement === first) {
    event.preventDefault();
    last.focus();
    return true;
  }
  if (!event.shiftKey && document.activeElement === last) {
    event.preventDefault();
    first.focus();
    return true;
  }
  return false;
}

function toast(text, kind = "") {
  const duplicate = Array.from(toastRoot.querySelectorAll(".toast")).find((item) => item.textContent === text);
  if (duplicate) {
    duplicate.remove();
  }
  const item = document.createElement("div");
  item.className = `toast ${kind}`;
  item.textContent = text;
  toastRoot.append(item);
  setTimeout(() => item.remove(), 3200);
}



function closeMobileDrawers() {
  agentbar?.classList.remove("mobile-open");
}

function toggleMobileDrawer() {
  agentbar?.classList.toggle("mobile-open");
}

function makeField(label, control) {
  const wrap = document.createElement("label");
  wrap.className = "modal-field";
  const title = document.createElement("span");
  title.textContent = label;
  if (control.type === "checkbox") wrap.append(control, title);
  else wrap.append(title, control);
  return wrap;
}

function composerSendMode() {
  try {
    return localStorage.getItem(COMPOSER_SEND_MODE_KEY) === "ctrlEnter" ? "ctrlEnter" : "enter";
  } catch {
    return "enter";
  }
}

function setComposerSendMode(mode) {
  try {
    localStorage.setItem(COMPOSER_SEND_MODE_KEY, mode === "ctrlEnter" ? "ctrlEnter" : "enter");
  } catch {
  }
}

function composerShortcutText() {
  return t(composerSendMode() === "ctrlEnter" ? "composer.shortcut.ctrlEnter" : "composer.shortcut.enter");
}


function updateScrollButton() {
  const distance = eventsEl.scrollHeight - eventsEl.scrollTop - eventsEl.clientHeight;
  scrollBottom.hidden = distance < 120;
}

function streamShouldStick() {
  return eventsEl.scrollHeight - eventsEl.scrollTop - eventsEl.clientHeight < 160;
}

function normalizeSessionEvent(event) {
  return {
    id: event.id,
    sessionId: event.sessionId || event.session_id,
    agentId: event.agentId || event.agent_id,
    kind: normalizeAgentEventKind(event.kind),
    title: event.title || "",
    text: event.text || "",
    attachments: event.attachments || [],
    timestampMs: event.timestampMs || event.timestamp_ms,
    local: event.local,
    streaming: event.streaming,
  };
}

function setConnection(label, cls) {
  statusText.textContent = label;
  statusEl.className = "conn-pill";
  statusDot.className = `conn-dot ${cls}`;
  bottomDot.className = `status-dot ${cls}`;
  bottomStatus.textContent = label;
}

function renderQuotaPill() {
  if (!quotaPill) return;
  const providers = state.providerUsage?.providers || [];
  const items = ["claude", "codex"]
    .map((name) => providers.find((provider) => provider.provider === name))
    .filter(Boolean);
  quotaPill.className = "quota-pill-list";
  quotaPill.title = "";
  quotaPill.replaceChildren();
  if (items.length) {
    items.forEach((item) => quotaPill.appendChild(quotaProviderPill(item)));
  } else {
    const empty = document.createElement("span");
    empty.className = "quota-pill unknown";
    empty.textContent = t("quota.unknown");
    quotaPill.appendChild(empty);
  }
  quotaPill.appendChild(quotaRefreshPill());
}

function quotaProviderPill(item) {
  const pill = document.createElement("span");
  const current = activeSession()?.provider === item.provider;
  pill.className = `quota-pill ${quotaTone(item)}${current ? " is-current" : ""}`;
  pill.title = `${current ? "目前使用中\n" : ""}${quotaTooltip(item)}`;
  pill.appendChild(quotaSummaryNode(item));
  return pill;
}

function quotaRefreshPill() {
  const button = document.createElement("button");
  button.type = "button";
  button.className = "quota-pill quota-refresh-pill";
  button.title = t("settings.quotaRefreshNow");
  button.textContent = "↻";
  button.setAttribute("aria-label", t("settings.quotaRefreshNow"));
  button.addEventListener("click", refreshQuotaUsageFromTopbar);
  return button;
}

async function refreshQuotaUsageFromTopbar(event) {
  event?.stopPropagation();
  const button = event?.currentTarget;
  if (button) button.disabled = true;
  const response = await command({ kind: "query", resource: "providerUsageRefresh" });
  if (button) button.disabled = false;
  if (response.ok) {
    state.providerUsage = response.data;
    renderQuotaPill();
  } else {
    toast(response.error || "額度刷新失敗", "err");
  }
}

function quotaSummaryNode(item) {
  const group = document.createElement("span");
  group.className = `quota-provider ${quotaTone(item)}`;

  const name = document.createElement("span");
  name.className = "quota-provider-name";
  name.textContent = providerLabel(item.provider);
  group.appendChild(name);

  const windows = quotaWindowsOf(item)
    .map((entry) => {
      const used = Math.max(0, Math.min(100, entry.window.utilization));
      return { text: `${Math.round(100 - used)}%`, label: entry.label || entry.short, left: 100 - used,
        tone: used < 70 ? "ok" : used < 90 ? "warn" : "bad" };
    });
  if (windows.length) {
    windows.forEach((windowItem) => {
      const usage = document.createElement("span");
      usage.className = `quota-window quota-meter ${windowItem.tone}`;
      usage.style.setProperty("--quota-left", `${windowItem.left}%`);
      usage.textContent = windowItem.text;
      usage.title = `${windowItem.label} 剩餘 ${windowItem.text}`;
      group.appendChild(usage);
    });
    if (item.stale) {
      const stale = document.createElement("span");
      stale.className = "quota-window warn";
      stale.textContent = t("quota.stale");
      group.appendChild(stale);
    }
  } else {
    const status = document.createElement("span");
    status.className = "quota-window quota-status";
    status.textContent = quotaStatusLabel(item.status);
    group.appendChild(status);
  }

  return group;
}

// 回傳用量窗口清單：優先用後端分好的 `windows`，否則退回 fiveHour／sevenDay。
function quotaWindowsOf(item) {
  const usable = (window) => window && Number.isFinite(window.utilization);
  if (Array.isArray(item?.windows) && item.windows.length) {
    return item.windows
      .filter(usable)
      .map((window) => ({
        label: window.label || window.key || "",
        short: window.key || window.label || "",
        window,
      }));
  }
  return [
    { label: "5 小時", short: "5h", window: item?.fiveHour },
    { label: "7 天", short: "7d", window: item?.sevenDay },
  ].filter((entry) => usable(entry.window));
}

// 回傳用量過期說明：上次成功查詢時間與最近一次錯誤。
function quotaStaleLines(item) {
  const lines = [];
  if (item.stale) {
    const at = Number(item.fetchedAt) > 0 ? new Date(Number(item.fetchedAt)).toLocaleString() : "";
    lines.push(at ? `用量資料已過期（上次成功查詢：${at}）` : "用量資料已過期");
  }
  if (item.lastError) lines.push(`查詢失敗：${item.lastError}`);
  return lines;
}

function formatUsageWindow(label, window, provider) {
  if (!window || typeof window.utilization !== "number") return "";
  const value = window.utilization;
  const pct = Math.round(value);
  const reset = resetHint(window.resetsAt);
  return {
    text: `${label} ${pct}%${reset ? ` ${reset}` : ""}`,
    tone: quotaWindowTone(provider, window),
  };
}

function quotaWindowTone(provider, window) {
  if (!window || typeof window.utilization !== "number") return "unknown";
  if (window.utilization >= 90) return "bad";
  if (window.utilization >= 80) return "warn";
  return "ok";
}

function resetHint(value) {
  if (!value) return "";
  const time = Date.parse(value);
  if (!Number.isFinite(time)) return "";
  const diff = time - Date.now();
  if (diff <= 0) return "now";
  const minutes = Math.max(1, Math.round(diff / 60000));
  if (minutes >= 1440) return `${Math.floor(minutes / 1440)}d${Math.floor((minutes % 1440) / 60)}h`;
  if (minutes >= 60) return `${Math.floor(minutes / 60)}h${String(minutes % 60).padStart(2, "0")}m`;
  return `${minutes}m`;
}

function quotaStatusLabel(status) {
  if (status === "available") return t("quota.available");
  if (status === "limited") return t("quota.limited");
  if (status === "exhausted") return t("quota.exhausted");
  if (status === "unavailable") return t("quota.unavailable");
  if (status === "unconfigured") return t("quota.unconfigured");
  if (status === "recent-failure") return t("quota.recentFailure");
  if (status === "not-logged-in") return t("quota.notLoggedIn");
  return t("quota.unknown");
}

function quotaTone(item) {
  if (!item.available || item.status === "unavailable" || item.status === "exhausted") return "bad";
  const windowTones = quotaWindowsOf(item).map((entry) => quotaWindowTone(item.provider, entry.window));
  if (windowTones.includes("bad")) return "bad";
  if (
    item.stale ||
    item.status === "limited" ||
    item.status === "recent-failure" ||
    item.status === "not-logged-in" ||
    windowTones.includes("warn")
  )
    return "warn";
  if (item.status === "available") return "ok";
  return "unknown";
}

function combinedQuotaTone(items) {
  if (items.some((item) => quotaTone(item) === "bad")) return "bad";
  if (items.some((item) => quotaTone(item) === "warn")) return "warn";
  if (items.some((item) => quotaTone(item) === "ok")) return "ok";
  return "unknown";
}

function quotaTooltip(item) {
  const lines = [`${providerLabel(item.provider)} ${quotaStatusLabel(item.status)}`];
  lines.push(...quotaStaleLines(item));
  if (item.source) lines.push(`${t("settings.quotaSource")}: ${item.source}`);
  if (item.note && !(item.lastError && item.note.includes(item.lastError))) lines.push(item.note);
  if (item.usageUrl) lines.push(item.usageUrl);
  if (item.lastFailure?.detail) lines.push(`last failure: ${item.lastFailure.detail}`);
  return lines.join("\n");
}

function classifyEvent(event) {
  if (event.kind === "error") return "error";
  if (event.kind === "thinking") return "thinking";
  if (isToolEvent(event)) return "tool";
  return event.kind === "user" || event.kind === "message.send" ? "user" : "assistant";
}

function normalizeAgentEventKind(kind) {
  if ([
    "user",
    "error",
    "thinking",
    "external",
    "tool",
    "tool_use",
    "tool.use",
    "agent.tool_use",
    "done",
    "completed",
    "complete",
    "agent.completed",
  ].includes(kind)) {
    return kind;
  }
  return "assistant";
}

function shouldRenderEvent(event) {
  if (!event) return false;
  return event.kind !== "system";
}

function displayEventText(event) {
  const text = event?.text || "";
  if (classifyEvent(event) !== "user") return text;
  return text.replace(/data:image\/[a-z0-9.+-]+;base64,[a-z0-9+/=\r\n]+/gi, "[圖片 data URL 已送出，畫面中省略]");
}

function eventAttachments(event) {
  return Array.isArray(event?.attachments) ? event.attachments.filter(Boolean) : [];
}

function renderEventAttachments(container, attachments) {
  const imageAttachments = attachments.filter((attachment) => attachment.kind === "image" && attachment.dataUrl);
  if (!imageAttachments.length) return;
  const grid = document.createElement("div");
  grid.className = "message-attachments";
  imageAttachments.forEach((attachment) => {
    const item = document.createElement("figure");
    item.className = "message-attachment";
    const image = document.createElement("img");
    image.src = attachment.dataUrl;
    image.alt = attachment.name || "image attachment";
    const caption = document.createElement("figcaption");
    caption.textContent = `${attachment.name || "image"} · ${window.CLItalkUtils.formatBytes(attachment.size)}`;
    item.append(image, caption);
    grid.append(item);
  });
  container.append(grid);
}

function renderEvent(event, append = true, renderKey = null, options = {}) {
  if (!shouldRenderEvent(event)) return;
  if (event.kind !== "thinking") dropTrailingStatePill();
  if (isToolEvent(event)) {
    attachToolBadge(event);
    return;
  }
  if (isDoneEvent(event)) {
    attachDoneBadge(event);
    return;
  }
  if (event.kind === "thinking") {
    renderStatePill(event, append, options);
    return;
  }
  const time = new Date(Number(event.timestampMs || Date.now())).toLocaleTimeString();
  if (classifyEvent(event) === "user") {
    const card = document.createElement("article");
    card.className = "event evt-user";
    if (renderKey) card.dataset.eventKey = renderKey;
    const displayText = displayEventText(event);
    card.dataset.eventText = displayText;
    card.innerHTML = `<div class="bubble"></div><div class="evt-time"></div>`;
    const bubble = card.querySelector(".bubble");
    bubble.classList.add("term");
    bubble.textContent = displayText;
    renderEventAttachments(bubble, eventAttachments(event));
    card.querySelector(".evt-time").textContent = time;
    makeEventReplyable(card, event, renderKey);
    if (append) eventsEl.append(card);
    else eventsEl.prepend(card);
  } else {
    const card = assistantCard(event, time, renderKey);
    if (renderKey) card.dataset.eventKey = renderKey;
    card.dataset.eventText = displayEventText(event);
    makeEventReplyable(card, event, renderKey);
    if (append) eventsEl.append(card);
    else eventsEl.prepend(card);
  }
  if (append && options.scroll !== false) eventsEl.scrollTop = eventsEl.scrollHeight;
  updateScrollButton();
}

function makeEventReplyable(card, event, renderKey = null) {
  if (!card || !event || !event.text || event.streaming || event.kind === "error") return;
  card.classList.add("replyable");
  card.title = t("composer.replyAction");
  card.setAttribute("role", "button");
  card.tabIndex = 0;
  const pick = (domEvent) => {
    if (domEvent.target?.closest?.("button, input, textarea, select, a, pre, code")) return;
    const selection = window.getSelection?.();
    if (selection && !selection.isCollapsed) return;
    setReplyTarget(event, renderKey);
  };
  card.addEventListener("click", pick);
  card.addEventListener("keydown", (domEvent) => {
    if (domEvent.key !== "Enter" && domEvent.key !== " ") return;
    domEvent.preventDefault();
    setReplyTarget(event, renderKey);
  });
}

function assistantCard(event, time = new Date(Number(event.timestampMs || Date.now())).toLocaleTimeString(), renderKey = null) {
  const card = document.createElement("article");
  card.className = `event evt-assistant ${event.kind === "error" ? "evt-error" : ""} ${
    event.streaming ? "streaming" : ""
  }`;
  card.innerHTML =
    '<div class="msg-card"><div class="msg-card-head"><span class="msg-avatar"></span><span class="msg-author"></span><span class="msg-card-time"></span></div><div class="msg-card-body md"></div></div>';
  const msg = card.querySelector(".msg-card");
  msg.dataset.agentId = event.agentId || "assistant";
  const avatar = card.querySelector(".msg-avatar");
  avatar.className = `msg-avatar ${agentAvatarClass(event)}`;
  avatar.textContent = agentInitial(event);
  card.querySelector(".msg-author").textContent = eventAuthor(event);
  card.querySelector(".msg-card-time").textContent = time;
  const body = card.querySelector(".msg-card-body");
  body.classList.remove("md");
  body.classList.add("term");
  body.textContent = event?.text || "";
  return card;
}

function eventAuthor(event) {
  if (event.kind === "error") return t("event.error");
  if (event.kind === "external") {
    const source = agentName(event);
    return event.title ? `外來訊息：${source} - ${event.title}` : `外來訊息：${source}`;
  }
  return agentName(event);
}

function dropTrailingStatePill() {
  const last = eventsEl.lastElementChild;
  if (last?.classList.contains("evt-state")) last.remove();
}

function typewriterText(event, renderKey = null) {
  const text = event?.text || "";
  if (!renderKey || !event?.streaming || event.kind === "error" || !text) {
    if (renderKey && !event?.streaming) delete state.typewriters[renderKey];
    return text;
  }
  const record = ensureTypewriter(renderKey, text);
  return record.chars.slice(0, record.visible).join("");
}

function ensureTypewriter(renderKey, text) {
  let record = state.typewriters[renderKey];
  const chars = Array.from(text);
  if (!record) {
    record = { chars, visible: 0, timer: null };
    state.typewriters[renderKey] = record;
  } else if (record.chars.join("") !== text) {
    record.chars = chars;
    record.visible = Math.min(record.visible, chars.length);
  }
  scheduleTypewriter(renderKey);
  return record;
}

function scheduleTypewriter(renderKey) {
  const record = state.typewriters[renderKey];
  if (!record || record.timer || record.visible >= record.chars.length) return;
  record.timer = window.setTimeout(() => {
    record.timer = null;
    const latest = state.typewriters[renderKey];
    if (!latest) return;
    latest.visible = Math.min(latest.visible + 1, latest.chars.length);
    const node = eventsEl.querySelector(`[data-event-key="${window.CLItalkUtils.cssEscape(renderKey)}"]`);
    const body = node?.querySelector(".msg-card-body");
    if (body) {
      window.CLItalkMessageRender.renderMessageBody(body, latest.chars.slice(0, latest.visible).join(""));
      if (streamShouldStick()) eventsEl.scrollTop = eventsEl.scrollHeight;
    }
    scheduleTypewriter(renderKey);
  }, 9);
}

let termFontSize = (() => {
  const stored = window.CLItalkUtils.storedNumber(MESSAGE_FONT_SIZE_KEY, window.CLItalkUtils.storedNumber(TERM_FONT_SIZE_KEY, 13));
  return TERM_FONT_SIZES.includes(stored) ? stored : 13;
})();

// 把目前字體大小套到中央對話文字（CSS 變數 --message-font-size，掛在 #main）。
function applyMessageFontSize() {
  const main = el("main");
  if (main) {
    main.style.setProperty("--message-font-size", `${termFontSize}px`);
  }
}

// 更新字體按鈕文字，顯示目前尺寸。
function renderTermFontSizeBtn() {
  if (termFontSizeBtn) {
    termFontSizeBtn.textContent = t("systemFn.termFontSize", { size: termFontSize });
  }
}

// 循環到下一個字體檔位：套用到對話文字、持久化並更新按鈕。
function cycleTermFontSize() {
  const idx = TERM_FONT_SIZES.indexOf(termFontSize);
  termFontSize = TERM_FONT_SIZES[(idx + 1) % TERM_FONT_SIZES.length];
  try {
    localStorage.setItem(MESSAGE_FONT_SIZE_KEY, String(termFontSize));
    localStorage.setItem(TERM_FONT_SIZE_KEY, String(termFontSize));
  } catch {
  }
  applyMessageFontSize();
  renderTermFontSizeBtn();
}

// 取得（必要時建立）中央 stream-json 事件視圖的 mount（#centralStream），掛在 #main 內、與 #events 同格。
function ensureCentralStreamMount() {
  let mount = document.getElementById("centralStream");
  if (!mount) {
    mount = document.createElement("div");
    mount.id = "centralStream";
    mount.className = "central-stream";
    eventsEl.insertAdjacentElement("afterend", mount);
  }
  return mount;
}

// 建立/重建中央 stream-json 事件視圖；接上 active session 的 /ws/stream。
function setupCentralStream() {
  if (!window.CLItalkStreamView) {
    const m = ensureCentralStreamMount();
    m.textContent = "stream 事件視圖模組載入失敗（stream-view.js）。";
    return null;
  }
  if (state.centralStream) {
    teardownCentralStream();
  }
  const mount = ensureCentralStreamMount();
  mount.innerHTML = "";
  const handle = window.CLItalkStreamView.create(mount, { token: apiToken });
  state.centralStream = { handle, mount };
  if (state.activeSessionId) {
    const session = activeSession();
    handle.connect(state.activeSessionId, session?.provider, !!session?.failoverPredecessorId);
    driveStreamStatusLine(state.activeSessionId);
  }
  return state.centralStream;
}

// 銷毀中央 stream 視圖並收掉連線。
function teardownCentralStream() {
  const view = state.centralStream;
  if (view) {
    try {
      view.handle.dispose();
    } catch {
    }
    if (view.mount) view.mount.innerHTML = "";
  }
  state.centralStream = null;
}

// stream 視圖版的 renderStream：換 session 就讓視圖重連 /ws/stream（內部會清屏）。
function renderStreamToEventStream() {
  const view = state.centralStream;
  if (!view) return;
  const sessionId = state.activeSessionId || null;
  if (sessionId && state.transcriptLoadedFor !== sessionId) {
    if (typeof view.handle.clearTranscript === "function" && view.handle.sessionId !== sessionId) {
      view.handle.clearTranscript();
    }
    loadSessionTranscript(sessionId);
  } else if (!sessionId) {
    state.transcriptLoadedFor = null;
    if (typeof view.handle.clearTranscript === "function") view.handle.clearTranscript();
  }
  const alreadyConnected =
    typeof view.handle.isConnected === "function" ? view.handle.isConnected() : true;
  if (view.handle.sessionId === sessionId && (alreadyConnected || !sessionId)) return;
  if (sessionId) {
    const session = activeSession();
    view.handle.connect(sessionId, session?.provider, !!session?.failoverPredecessorId);
  } else {
    view.handle.close();
    view.handle.clear();
  }
}

function renderStream(options = {}) {
  renderStreamToEventStream(options);
}

const ACTIVITY_PLATFORMS = {
  telegram: { label: "TG", title: "Telegram" },
  discord: { label: "DC", title: "Discord" },
  butler: { label: "管家", title: "系統管家" },
  web: { label: "Web", title: "網頁 session" },
};

function activityPlatformMeta(platform) {
  return ACTIVITY_PLATFORMS[platform] || { label: platform || "?", title: platform || "未知" };
}

// status → 狀態點的語意 class + 中文標籤。
function activityStatusMeta(status) {
  if (status === "thinking") return { cls: "thinking", label: "思考中" };
  if (status === "running-tool") return { cls: "tool", label: "執行工具" };
  return { cls: "idle", label: "閒置" };
}

// 把 lastActivityMs（最後活動的 epoch 毫秒時間戳）轉成相對時間字串。
function activityRelativeTime(lastActivityMs) {
  if (lastActivityMs == null || Number.isNaN(Number(lastActivityMs))) return "—";
  const ts = Number(lastActivityMs);
  const diff = Date.now() - ts;
  if (diff < 0) return "剛剛";
  const sec = Math.floor(diff / 1000);
  if (sec < 5) return "剛剛";
  if (sec < 60) return `${sec} 秒前`;
  const min = Math.floor(sec / 60);
  if (min < 60) return `${min} 分鐘前`;
  const hr = Math.floor(min / 60);
  if (hr < 24) return `${hr} 小時前`;
  const day = Math.floor(hr / 24);
  if (day < 30) return `${day} 天前`;
  return new Date(ts).toLocaleDateString();
}

// 偵測「剛變活躍」：本輪 lastActivityMs 大於上輪記錄即標為 fresh（目前開著的 session 不標）。回傳是否有新活動。
function detectFreshActivity(sessions) {
  let hasNew = false;
  const lastSeen = state.activityLastSeenMs;
  sessions.forEach((session) => {
    const id = session.id;
    const cur = Number(session.lastActivityMs || 0);
    const prev = Number(lastSeen[id] || 0);
    if (prev && cur > prev && id !== state.activeSessionId) {
      state.activityFresh.add(id);
      hasNew = true;
    }
    lastSeen[id] = cur;
  });
  return hasNew;
}

// 建立 inline SVG 圖示字串（currentColor 上色，跟隨主題）。
function activityIconSvg(kind) {
  if (kind === "bubble") {
    return (
      '<svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" ' +
      'stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round">' +
      '<path d="M4 5.5h16v10H9l-4 3.5v-3.5H4z"></path></svg>'
    );
  }
  return "";
}

// 依 session id 從 /api/activity 的 sessions 陣列取得活動 metadata，查無回 null。
function activityById(sessionId) {
  if (!sessionId) return null;
  const sessions = state.activitySessions || [];
  return sessions.find((item) => item && item.id === sessionId) || null;
}

// 在 session 列補上「平台徽章 + 相對時間」與回合數；查無活動資料時不補。
function appendSessionActivityMeta(row, session) {
  const info = activityById(session?.id);
  if (!info) return;
  const platform = activityPlatformMeta(info.platform);
  const activitySlot = row.querySelector(".session-card-activity");
  if (activitySlot && !activitySlot.querySelector(".activity-badge")) {
    const badge = document.createElement("span");
    badge.className = "activity-badge activity-badge-" + (info.platform || "web");
    badge.textContent = platform.label;
    badge.title = platform.title;
    const time = document.createElement("span");
    time.className = "activity-time";
    time.textContent = activityRelativeTime(info.lastActivityMs);
    activitySlot.append(badge, time);
  }
  const endSlot = row.querySelector(".session-card-statusend");
  if (endSlot && !endSlot.querySelector(".activity-turns")) {
    const turns = document.createElement("span");
    turns.className = "activity-turns";
    turns.textContent = `${Number(info.turnCount || 0)} 回合`;
    endSlot.insertBefore(turns, endSlot.firstChild);
  }
}

// 抓「身分鍵(平台:id) → principalId」對應表，存進 state.principalByIdentity；失敗時沿用舊值。
async function refreshPrincipals() {
  try {
    const res = await apiFetch("/api/principals");
    if (!res.ok) return;
    const data = await res.json();
    if (data && data.principals && typeof data.principals === "object") {
      state.principalByIdentity = data.principals;
    }
  } catch {
  }
}

async function pollActivity() {
  if (!streamJsonEnabled) return;
  void refreshPrincipals();
  let data = null;
  try {
    const res = await apiFetch("/api/activity");
    if (!res.ok) return;
    data = await res.json();
  } catch {
    return;
  }
  const sessions = Array.isArray(data?.sessions) ? data.sessions : [];
  detectFreshActivity(sessions);
  state.activitySessions = sessions;
}

let lastTranscriptSig = "";
function transcriptSig(sessionId, data) {
  const turns = Array.isArray(data && data.turns) ? data.turns : [];
  return JSON.stringify([sessionId, data && data.ownerViewable, turns]);
}
async function pollActiveTranscript() {
  if (!streamJsonEnabled) return;
  const sessionId = state.activeSessionId;
  if (!sessionId) return;
  const view = state.centralStream;
  if (!view || !view.handle || typeof view.handle.renderTranscript !== "function") return;
  let data = null;
  try {
    const res = await apiFetch(`/api/session/${encodeURIComponent(sessionId)}/transcript`);
    if (!res.ok) return;
    data = await res.json();
  } catch {
    return;
  }
  if (state.activeSessionId !== sessionId) return;
  driveStreamStatusLine(sessionId);
  const sig = transcriptSig(sessionId, data);
  if (sig === lastTranscriptSig) return;
  lastTranscriptSig = sig;
  state.ownerViewableBySession = state.ownerViewableBySession || {};
  state.ownerViewableBySession[sessionId] = data.ownerViewable !== false;
  updateComposerBusy();
  try {
    view.handle.renderTranscript(data);
  } catch {
  }
}

function startActivityPolling() {
  if (!streamJsonEnabled) return;
  if (state.activityPollTimer) return;
  void pollActivity();
  state.activityPollTimer = setInterval(() => {
    void pollActivity();
  }, 3500);
  if (!state.transcriptPollTimer) {
    state.transcriptPollTimer = setInterval(() => {
      void pollActiveTranscript();
    }, 1500);
  }
}

// 載入並渲染某 session 的持久逐字稿。
async function loadSessionTranscript(sessionId) {
  if (!streamJsonEnabled) return;
  const view = state.centralStream;
  if (!view || !view.handle || typeof view.handle.renderTranscript !== "function") return;
  if (!sessionId) return;
  state.transcriptLoadedFor = sessionId;
  let data = null;
  try {
    const res = await apiFetch(`/api/session/${encodeURIComponent(sessionId)}/transcript`);
    if (!res.ok) return;
    data = await res.json();
  } catch {
    return;
  }
  if (state.activeSessionId !== sessionId) return;
  state.ownerViewableBySession = state.ownerViewableBySession || {};
  state.ownerViewableBySession[sessionId] = data.ownerViewable !== false;
  updateComposerBusy();
  lastTranscriptSig = transcriptSig(sessionId, data);
  driveStreamStatusLine(sessionId);
  try {
    view.handle.renderTranscript(data);
  } catch {
  }
}

let activeTranscriptRefreshTimer = null;
function refreshActiveTranscriptSoon() {
  if (!streamJsonEnabled) return;
  if (activeTranscriptRefreshTimer) return;
  activeTranscriptRefreshTimer = setTimeout(() => {
    activeTranscriptRefreshTimer = null;
    void pollActiveTranscript();
  }, 200);
}

function activeSession() {
  return state.sessions.find((session) => session.id === state.activeSessionId) || null;
}

// session 小卡的狀態字串：`{provider} / 執行中 · {續接|新回合}`，已封存為 `{provider} / 已封存`。
function sessionCardStatusText(session) {
  if (!session) return "待命";
  const continuity = session.providerSessionId ? "續接" : "新回合";
  return `${session.provider || "claude"} / ${
    session.status === "archived" ? "已封存" : `執行中 · ${continuity}`
  }`;
}

// 把 session 的小卡字串與 live 步驟推到底部狀態列；執行中時附「· 步驟」並亮起呼吸圓點。
function driveStreamStatusLine(sessionId) {
  const session = state.sessions.find((s) => s.id === sessionId) || null;
  const cardText = sessionCardStatusText(session);
  let working = false;
  let isTool = false;
  let stepText = "";
  if (session && session.status !== "archived") {
    const badge = liveSessionBadge(sessionId);
    if (badge) {
      working = true;
      isTool = badge.kind === "tool";
      stepText = badge.text;
    }
  }
  const fnStatus = el("systemFnStatus");
  if (fnStatus) {
    const fnText = fnStatus.querySelector(".system-fn-status-text");
    if (fnText) fnText.textContent = cardText;
    const fnStep = fnStatus.querySelector(".system-fn-step-text");
    if (fnStep) fnStep.textContent = stepText;
    fnStatus.classList.toggle("is-working", working);
    fnStatus.classList.toggle("is-tool", working && isTool);
  }
  const view = state.centralStream;
  if (view && view.handle && typeof view.handle.setStatusLine === "function") {
    view.handle.setStatusLine(working && stepText ? cardText + " · " + stepText : cardText, working);
  }
}

function butlerForSession(session = activeSession()) {
  if (!session) return null;
  if (subsystemForSession(session)) {
    return state.butlers.find((butler) => butler.id === SYSTEM_BUTLER_ID) || null;
  }
  if (session.rootAgentId) {
    const byRoot = state.butlers.find((butler) => butler.id === session.rootAgentId);
    if (byRoot) return byRoot;
  }
  return null;
}

function activeConversationName(session = activeSession()) {
  const subsystem = subsystemForSession(session);
  if (subsystem) return subsystemDisplayName(subsystem);
  const butler = butlerForSession(session);
  if (butler) return butler.nick || butler.id;
  return session?.name || session?.id || "session";
}

function isToolEvent(event) {
  return ["tool", "tool_use", "tool.use", "agent.tool_use"].includes(event?.kind);
}

function isDoneEvent(event) {
  return ["done", "completed", "complete", "agent.completed"].includes(event?.kind);
}

function agentName(event) {
  const id = event?.agentId || "";
  const session = activeSession();
  const subsystem = subsystemForAgent(id) || subsystemForSession(session);
  if (subsystem) return subsystemDisplayName(subsystem);
  const butler = state.butlers.find((item) => item.id === id);
  if (butler) return butler.nick || butler.id;
  if (id === "user") return "user";
  if (id && id !== "assistant" && id !== "adapter") return id;
  if (session?.kind === "butler") {
    const butlerBySession = state.butlers.find((item) => item.id === session.rootAgentId);
    if (butlerBySession) return butlerBySession.nick || butlerBySession.id;
  }
  return session?.provider ? providerLabel(session.provider) : "系統管家";
}

function providerLabel(provider) {
  if (provider === "codex") return "Codex";
  if (provider === "claude") return "Claude";
  return provider || "assistant";
}

function agentInitial(event) {
  if (agentIsSub(event)) return "◇";
  return providerGlyph(agentProvider(event));
}

function agentAvatarClass(event) {
  return agentIsSub(event) ? "sub" : agentProvider(event);
}

function agentProvider(event) {
  const id = event?.agentId || "";
  const butler = state.butlers.find((item) => item.id === id);
  if (butler?.provider) return butler.provider;
  const sessionByRoot = state.sessions.find((session) => session.rootAgentId === id);
  if (sessionByRoot?.provider) return sessionByRoot.provider;
  const session = activeSession();
  if (session?.provider) return session.provider;
  return "claude";
}

function agentIsSub(event) {
  const id = event?.agentId || "";
  if (event?.role === "sub" || event?.agentRole === "sub") return true;
  if (!id || ["assistant", "adapter", "user"].includes(id)) return false;
  if (state.butlers.some((item) => item.id === id)) return false;
  if (state.sessions.some((session) => session.rootAgentId === id)) return false;
  return /^sub[_-]|^agent[_-]|^explore/i.test(id);
}

function providerGlyph(provider) {
  return provider === "codex" ? "◈" : "◆";
}

function renderStatePill(event, append = true, options = {}) {
  const wrap = document.createElement("article");
  wrap.className = "event evt-state";
  const pill = document.createElement("div");
  pill.className = `state-pill ${event.kind === "tool" ? "tool" : "thinking"}`;
  pill.innerHTML = `<span class="dots"><span></span><span></span><span></span></span><span class="state-label"></span>`;
  pill.querySelector(".state-label").textContent = event.text || "思考中";
  wrap.append(pill);
  if (append) eventsEl.append(wrap);
  else eventsEl.prepend(wrap);
  if (append && options.scroll !== false) eventsEl.scrollTop = eventsEl.scrollHeight;
  updateScrollButton();
}

function liveStatusKey(sessionId) {
  return sessionId || "__runtime__";
}

function statusAppliesToActive(status) {
  if (status?.sessionId) return status.sessionId === state.activeSessionId;
  return !state.activeSessionId;
}

function statusIsClear(status) {
  return ["done", "clear", "idle", "completed", "complete"].includes(status?.kind) || status?.done === true;
}

function clearLiveStatusForSession(sessionId) {
  delete state.liveStatuses[liveStatusKey(sessionId)];
  if (typeof scheduleSessionLiveRepaint === "function") scheduleSessionLiveRepaint();
}

function clearLiveStatusForTurn(data) {
  const sessionIds = new Set();
  (Array.isArray(data?.agentEvents) ? data.agentEvents : []).forEach((event) => {
    const sessionId = event?.sessionId || event?.session_id;
    if (sessionId) sessionIds.add(sessionId);
  });
  const assistantSession = data?.assistant?.session?.id || data?.session?.id;
  if (assistantSession) sessionIds.add(assistantSession);
  sessionIds.forEach((sessionId) => clearLiveStatusForSession(sessionId));
  if (sessionIds.size) {
    state.agentEvents = state.agentEvents.filter((event) => !(event.streaming && sessionIds.has(event.sessionId)));
  }
}

function upsertStreamingPartial(data) {
  const sessionId = data?.sessionId || state.activeSessionId;
  const text = data?.text || "";
  if (!sessionId || !text) return;
  const agentId = data.agentId || "adapter";
  const id = `partial_${sessionId}_${agentId}`;
  const existing = state.agentEvents.find((event) => event.id === id);
  const timestampMs = Number(data.timestampMs || Date.now());
  if (existing) {
    existing.text = text;
    existing.timestampMs = timestampMs;
  } else {
    state.agentEvents.push({
      id,
      sessionId,
      agentId,
      kind: "message",
      text,
      timestampMs,
      local: true,
      streaming: true,
    });
  }
  removeLocalThinkingForSession(sessionId);
  if (!state.liveStatuses[liveStatusKey(sessionId)]) {
    state.liveStatuses[liveStatusKey(sessionId)] = {
      kind: "thinking",
      text: "撰寫回覆",
      agentId,
      sessionId,
      timestampMs: Date.now(),
    };
  }
  scheduleSessionLiveRepaint();
  state.agentEvents.sort((left, right) => Number(left.timestampMs || 0) - Number(right.timestampMs || 0));
  if (state.activeSessionId === sessionId) renderStream();
}

function removeLocalThinkingForSession(sessionId) {
  if (!sessionId) return;
  state.agentEvents = state.agentEvents.filter(
    (event) => !(event.local && event.sessionId === sessionId && normalizeAgentEventKind(event.kind) === "thinking")
  );
}

function renderLiveStatusForActive() {
}

// 記錄 live 狀態事件（與持久對話事件分開存放）；狀態為清除類時移除該 session 的狀態。
function updateLiveStatus(status) {
  if (!status) return;
  if (statusIsClear(status)) {
    clearLiveStatusForSession(status.sessionId);
    if (statusAppliesToActive(status)) dropTrailingStatePill();
    return;
  }
  const normalized = {
    kind: status.kind || "thinking",
    text: status.text || "思考中",
    agentId: status.agentId,
    sessionId: status.sessionId,
    timestampMs: Date.now(),
  };
  if (normalized.sessionId) removeLocalThinkingForSession(normalized.sessionId);
  state.liveStatuses[liveStatusKey(normalized.sessionId)] = normalized;
  scheduleSessionLiveRepaint();
  if (!statusAppliesToActive(normalized)) return;
  renderLiveStatusForActive({ scroll: false });
}

// 回傳該 session 的小標描述：{ running, text, kind } 或 null（閒置）。
function liveSessionBadge(sessionId) {
  if (!sessionId) return null;
  const status = state.liveStatuses[liveStatusKey(sessionId)];
  if (!status) return null;
  const kind = status.kind || "thinking";
  let text = status.text || (kind === "tool" ? "使用工具" : "執行中");
  if (kind === "tool" && !/^🔧/.test(text)) text = `🔧 ${text}`;
  return { running: true, text, kind };
}

// 在 session 列上套用即時狀態小標：有狀態就建/更新 .session-live，閒置就移除。
function applySessionLiveBadge(row, sessionId) {
  if (!row) return;
  const badge = liveSessionBadge(sessionId);
  let el = row.querySelector(".session-live");
  if (!badge) {
    if (el) el.remove();
    row.classList.remove("is-running");
    return;
  }
  const host =
    row.querySelector(".session-card-statusend") ||
    row.querySelector(".session-card-statusrow") ||
    row.querySelector(".session-card-main") ||
    row;
  if (!el) {
    el = document.createElement("span");
    el.className = "session-live";
    host.appendChild(el);
  } else if (el.parentElement !== host) {
    host.appendChild(el);
  }
  el.classList.toggle("tool", badge.kind === "tool");
  const label = `● ${badge.text}`;
  if (el.textContent !== label) el.textContent = label;
  el.title = badge.text;
  row.classList.add("is-running");
}

let sessionLiveRepaintScheduled = false;
// 更新所有已渲染 session 列的即時小標（rAF 節流，同一影格內多次呼叫只跑一次）。
function scheduleSessionLiveRepaint() {
  if (sessionLiveRepaintScheduled) return;
  sessionLiveRepaintScheduled = true;
  const run = () => {
    sessionLiveRepaintScheduled = false;
    document.querySelectorAll(".session-card[data-session-id]").forEach((row) => {
      applySessionLiveBadge(row, row.getAttribute("data-session-id"));
    });
  };
  if (typeof window.requestAnimationFrame === "function") window.requestAnimationFrame(run);
  else window.setTimeout(run, 120);
}

function latestAgentCard(agentId) {
  const selector = agentId
    ? `.msg-card[data-agent-id="${window.CLItalkUtils.cssEscape(String(agentId))}"]`
    : ".msg-card";
  const cards = eventsEl.querySelectorAll(selector);
  return cards.length ? cards[cards.length - 1] : null;
}

function attachDoneBadge(event) {
  renderDoneInline(event);
}

function makeDoneBadge(event) {
  const badge = document.createElement("button");
  badge.type = "button";
  badge.className = "done-badge";
  badge.textContent = "✓";
  badge.dataset.name = agentName(event);
  badge.dataset.summary = event.summary || event.text || "已完成";
  badge.title = `${badge.dataset.name} 已完成：${badge.dataset.summary}`;
  badge.addEventListener("click", (e) => {
    e.stopPropagation();
    togglePopover(badge, "done-popover", () => {
      const frag = document.createDocumentFragment();
      const head = document.createElement("div");
      head.className = "done-popover-head";
      head.innerHTML = `<span class="done-popover-glyph">✓</span><span class="done-popover-title">已完成</span>`;
      frag.append(head);
      const name = document.createElement("div");
      name.className = "done-popover-name";
      name.textContent = badge.dataset.name || "";
      frag.append(name);
      const body = document.createElement("div");
      body.className = "done-popover-body";
      body.textContent = badge.dataset.summary || "已完成";
      frag.append(body);
      return frag;
    });
  });
  return badge;
}

function renderDoneInline(event) {
  const summary = (event.summary || event.text || "").trim();
  if (summary && summary !== "已完成") {
    const card = assistantCard({ ...event, kind: "assistant", text: summary });
    eventsEl.append(card);
    eventsEl.scrollTop = eventsEl.scrollHeight;
    updateScrollButton();
    return;
  }
  const wrap = document.createElement("article");
  wrap.className = "event evt-done-inline";
  const row = document.createElement("div");
  row.className = "done-inline";
  row.append(makeDoneBadge(event));
  const text = document.createElement("span");
  text.className = "done-inline-text";
  text.textContent = `${agentName(event)} 已完成`;
  row.append(text);
  wrap.append(row);
  eventsEl.append(wrap);
  eventsEl.scrollTop = eventsEl.scrollHeight;
  updateScrollButton();
}

function parseToolEvent(event) {
  const text = event.text || "";
  const [first, ...rest] = text.split(/\r?\n/);
  const parts = first.split(":");
  if (parts.length > 1) {
    return { tool: parts.shift().trim() || "工具", detail: [parts.join(":").trim(), ...rest].filter(Boolean).join("\n") };
  }
  return { tool: "工具", detail: text };
}

function attachToolBadge(event) {
  renderToolInline(event);
}

function makeToolBadge(event) {
  const badge = document.createElement("button");
  badge.type = "button";
  badge.className = "tool-badge";
  badge.innerHTML = `<span class="tool-badge-glyph">T</span><span class="tool-badge-count">1</span>`;
  badge._tools = [parseToolEvent(event)];
  badge._count = badge.querySelector(".tool-badge-count");
  updateToolBadgeTitle(badge);
  badge.addEventListener("click", (e) => {
    e.stopPropagation();
    togglePopover(badge, "tool-popover", () => {
      const frag = document.createDocumentFragment();
      const head = document.createElement("div");
      head.className = "tool-popover-head";
      head.innerHTML = `<span class="tool-popover-glyph">T</span><span class="tool-popover-title">工具操作（${badge._tools.length}）</span>`;
      frag.append(head);
      const list = document.createElement("div");
      list.className = "tool-popover-list";
      badge._tools.forEach((tool) => {
        const row = document.createElement("div");
        row.className = "tool-popover-item";
        const name = document.createElement("span");
        name.className = "tool-popover-name";
        name.textContent = tool.tool || "工具";
        row.append(name);
        if (tool.detail) {
          const detail = document.createElement("span");
          detail.className = "tool-popover-detail";
          detail.textContent = tool.detail;
          row.append(detail);
        }
        list.append(row);
      });
      frag.append(list);
      return frag;
    });
  });
  return badge;
}

function pushToolBadge(badge, event) {
  badge._tools = badge._tools || [];
  badge._tools.push(parseToolEvent(event));
  if (badge._count) badge._count.textContent = String(badge._tools.length);
  updateToolBadgeTitle(badge);
}

function updateToolBadgeTitle(badge) {
  badge.title = `工具操作 ${badge._tools?.length || 0} 次，點擊查看`;
}

function renderToolInline(event) {
  const last = eventsEl.lastElementChild;
  if (last?.classList.contains("evt-tool-inline") && last._agentId === event.agentId) {
    const badge = last.querySelector(".tool-badge");
    if (badge) {
      pushToolBadge(badge, event);
      const text = last.querySelector(".tool-inline-text");
      if (text) text.textContent = `${agentName(event)} 工具操作 ${badge._tools.length} 次`;
      return;
    }
  }
  const wrap = document.createElement("article");
  wrap.className = "event evt-tool-inline";
  wrap._agentId = event.agentId;
  const row = document.createElement("div");
  row.className = "tool-inline";
  row.append(makeToolBadge(event));
  const text = document.createElement("span");
  text.className = "tool-inline-text";
  text.textContent = `${agentName(event)} 工具操作 1 次`;
  row.append(text);
  wrap.append(row);
  eventsEl.append(wrap);
  eventsEl.scrollTop = eventsEl.scrollHeight;
  updateScrollButton();
}

let openPopover = null;

function closePopover() {
  if (openPopover?.parentNode) openPopover.parentNode.removeChild(openPopover);
  openPopover = null;
}

function togglePopover(owner, className, build) {
  if (openPopover?._owner === owner) {
    closePopover();
    return;
  }
  closePopover();
  const pop = document.createElement("div");
  pop.className = className;
  pop._owner = owner;
  pop.append(build());
  document.body.append(pop);
  const rect = owner.getBoundingClientRect();
  const margin = 8;
  const gap = 6;
  const popRect = pop.getBoundingClientRect();
  let top = rect.bottom + gap;
  if (top + popRect.height > window.innerHeight - margin) top = Math.max(margin, rect.top - gap - popRect.height);
  let left = rect.right - popRect.width;
  left = Math.max(margin, Math.min(left, window.innerWidth - margin - popRect.width));
  pop.style.top = `${Math.round(top)}px`;
  pop.style.left = `${Math.round(left)}px`;
  openPopover = pop;
}

document.addEventListener("click", (event) => {
  if (!openPopover) return;
  if (openPopover.contains(event.target)) return;
  if (openPopover._owner?.contains(event.target)) return;
  closePopover();
});

function pushRuntimeEvent(event) {
  if (!event) return;
  state.events.push(event);
  if (!state.activeSessionId) renderStream();
}

function pushAgentEvent(event) {
  if (!event) return;
  const normalized = normalizeSessionEvent(event);
  if (normalized.id != null && state.agentEvents.some((item) => item.id === normalized.id)) return;
  state.agentEvents.push(normalized);
  if (state.activeSessionId === normalized.sessionId) renderStream();
}

function mergeAgentEvents(events) {
  const incoming = Array.isArray(events) ? events.filter(Boolean).map(normalizeSessionEvent) : [];
  if (incoming.length === 0) return;
  const seenIds = new Set(state.agentEvents.map((event) => event.id).filter((id) => id != null));
  incoming.forEach((event) => {
    if (event.id != null && seenIds.has(event.id)) return;
    state.agentEvents.push(event);
    if (event.id != null) seenIds.add(event.id);
  });
  state.agentEvents.sort((left, right) => Number(left.timestampMs || 0) - Number(right.timestampMs || 0));
}

function mergeRuntimeEvents(events) {
  const incoming = Array.isArray(events) ? events.filter(Boolean) : [];
  if (incoming.length === 0) return;
  const seenIds = new Set(state.events.map((event) => event.id).filter((id) => id != null));
  incoming.forEach((event) => {
    if (event.id != null && seenIds.has(event.id)) return;
    state.events.push(event);
    if (event.id != null) seenIds.add(event.id);
  });
  state.events.sort((left, right) => Number(left.timestampMs || 0) - Number(right.timestampMs || 0));
}

function composerSessionKey(sessionId = state.activeSessionId) {
  return sessionId || "__runtime__";
}

function isComposerBusy(sessionId = state.activeSessionId) {
  return Boolean(state.sendingBySession[composerSessionKey(sessionId)]);
}

function queuedComposerDrafts(sessionId = state.activeSessionId) {
  const drafts = state.queuedComposerBySession[composerSessionKey(sessionId)];
  return normalizeQueuedDrafts(drafts);
}

function hasComposerDraft(baseText = input.value.trim(), attachments = state.composerAttachments) {
  return Boolean(baseText || attachments.length > 0);
}

function queuedComposerSummary(draft) {
  const text = (draft?.baseText || "").replace(/\s+/g, " ").trim();
  if (text) return text.length > 80 ? `${text.slice(0, 77)}...` : text;
  return draft?.attachments?.length ? t("composer.attachmentSummary", { count: draft.attachments.length }) : "";
}

function setQueuedComposerDraft(sessionId, baseText, attachments, replyTarget = currentReplyTarget(sessionId)) {
  const key = composerSessionKey(sessionId);
  const draft = {
    baseText,
    attachments: attachments.slice(),
    replyTarget,
  };
  state.queuedComposerBySession[key] = queuedComposerDrafts(sessionId).concat(draft);
  saveQueuedComposerDrafts();
  updateComposerBusy();
  toast(t("composer.queued"), "ok");
}

function restoreQueuedComposerDraft(sessionId, draft) {
  const key = composerSessionKey(sessionId);
  state.queuedComposerBySession[key] = [draft].concat(queuedComposerDrafts(sessionId));
  saveQueuedComposerDrafts();
  updateComposerBusy();
}

function takeAllQueuedComposerDrafts(sessionId) {
  const key = composerSessionKey(sessionId);
  const drafts = queuedComposerDrafts(sessionId);
  delete state.queuedComposerBySession[key];
  saveQueuedComposerDrafts();
  updateComposerBusy();
  return drafts;
}

function restoreQueuedComposerDrafts(sessionId, drafts) {
  if (!Array.isArray(drafts) || drafts.length === 0) return;
  const key = composerSessionKey(sessionId);
  state.queuedComposerBySession[key] = drafts.concat(queuedComposerDrafts(sessionId));
  saveQueuedComposerDrafts();
  updateComposerBusy();
}

function combineQueuedComposerDrafts(drafts) {
  const attachments = [];
  const textParts = [];
  drafts.forEach((draft) => {
    const text = (draft?.baseText || "").trim();
    const reply = buildReplyText(draft?.replyTarget);
    if (text || reply) textParts.push(`${reply}${text}`.trim());
    if (Array.isArray(draft?.attachments)) attachments.push(...draft.attachments);
  });
  return {
    baseText: textParts.join("\n\n"),
    attachments,
  };
}

function removeQueuedComposerDraft(sessionId, index) {
  const key = composerSessionKey(sessionId);
  const drafts = queuedComposerDrafts(sessionId);
  drafts.splice(index, 1);
  if (drafts.length) state.queuedComposerBySession[key] = drafts;
  else delete state.queuedComposerBySession[key];
  saveQueuedComposerDrafts();
  updateComposerBusy();
}

function replySessionKey(sessionId = state.activeSessionId) {
  return composerSessionKey(sessionId);
}

function replyAuthorName(event) {
  return classifyEvent(event) === "user" ? "使用者" : agentName(event);
}

function compactReplyText(text, limit = 220) {
  const clean = String(text || "").replace(/\s+/g, " ").trim();
  return clean.length > limit ? `${clean.slice(0, limit - 3)}...` : clean;
}

function setReplyTarget(event, renderKey = null) {
  const key = replySessionKey(event.sessionId || state.activeSessionId);
  state.replyTargetBySession[key] = {
    id: event.id ?? renderKey ?? `event_${Date.now()}`,
    sessionId: event.sessionId || state.activeSessionId || null,
    author: replyAuthorName(event),
    kind: classifyEvent(event),
    text: displayEventText(event),
  };
  renderReplyPreview();
  input.focus();
}

function clearReplyTarget(sessionId = state.activeSessionId) {
  delete state.replyTargetBySession[replySessionKey(sessionId)];
  renderReplyPreview();
}

function currentReplyTarget(sessionId = state.activeSessionId) {
  return state.replyTargetBySession[replySessionKey(sessionId)] || null;
}

function buildReplyText(replyTarget) {
  if (!replyTarget) return "";
  const quote = compactReplyText(replyTarget.text, 900);
  return `回覆對象：${replyTarget.author}\n引用內容：\n> ${quote.replace(/\n/g, "\n> ")}\n\n`;
}

function renderReplyPreview() {
  if (!replyPreview) return;
  const replyTarget = currentReplyTarget();
  replyPreview.innerHTML = "";
  replyPreview.hidden = !replyTarget;
  form.classList.toggle("has-reply", Boolean(replyTarget));
  if (!replyTarget) return;

  const meta = document.createElement("div");
  meta.className = "reply-preview-meta";
  const label = document.createElement("strong");
  label.textContent = t("composer.replyingTo", { name: replyTarget.author });
  const snippet = document.createElement("span");
  snippet.textContent = compactReplyText(replyTarget.text, 140);
  meta.append(label, snippet);

  const clear = document.createElement("button");
  clear.type = "button";
  clear.textContent = "×";
  clear.title = t("composer.clearReply");
  clear.setAttribute("aria-label", t("composer.clearReply"));
  clear.addEventListener("click", () => clearReplyTarget());
  replyPreview.append(meta, clear);
}

function renderQueuedComposerList(drafts) {
  if (!queueList) return;
  queueList.innerHTML = "";
  queueList.hidden = drafts.length === 0;
  drafts.forEach((draft, index) => {
    const item = document.createElement("div");
    item.className = "queue-item";
    const order = document.createElement("strong");
    order.textContent = `#${index + 1}`;
    const text = document.createElement("span");
    text.textContent = queuedComposerSummary(draft);
    const remove = document.createElement("button");
    remove.type = "button";
    remove.textContent = "×";
    remove.setAttribute("aria-label", `移除第 ${index + 1} 筆待命內容`);
    remove.addEventListener("click", () => removeQueuedComposerDraft(state.activeSessionId, index));
    item.append(order, text, remove);
    queueList.append(item);
  });
}

// 目前選定 session 是否「擁有者可看」（可對話）；僅在明確為 false 時回 false，未知時回 true。
function activeSessionOwnerViewable() {
  const id = state.activeSessionId;
  if (!id) return true;
  const map = state.ownerViewableBySession || {};
  return map[id] !== false;
}

function updateComposerBusy() {
  if (streamJsonEnabled) {
    if (!activeSessionOwnerViewable()) {
      input.disabled = true;
      input.value = "";
      if (attachmentButton) attachmentButton.disabled = true;
      input.placeholder = t("composer.otherUserReadonly");
      sendButton.disabled = true;
      sendButton.textContent = ">";
      sendButton.classList.remove("stop", "queue");
      renderQueuedComposerList([]);
      form.classList.add("composer-readonly");
      form.classList.remove("composer-busy", "composer-queued");
      form.dataset.queuedLabel = "";
      renderReplyPreview();
      return;
    }
    form.classList.remove("composer-readonly");
    input.disabled = false;
    if (attachmentButton) attachmentButton.disabled = false;
    input.placeholder = t("composer.placeholder", {
      name: activeConversationName(),
      shortcut: composerShortcutText(),
    });
    const busyStream = isComposerBusy();
    sendButton.disabled = false;
    sendButton.textContent = busyStream ? t("composer.stop") : ">";
    sendButton.classList.toggle("stop", busyStream);
    sendButton.classList.remove("queue");
    renderQueuedComposerList([]);
    form.classList.toggle("composer-busy", busyStream);
    form.classList.remove("composer-queued");
    form.dataset.queuedLabel = "";
    renderReplyPreview();
    return;
  }
  form.classList.remove("composer-readonly");
  const busy = isComposerBusy();
  const queuedDrafts = queuedComposerDrafts();
  input.disabled = false;
  if (attachmentButton) attachmentButton.disabled = false;
  input.placeholder = t("composer.terminalPlaceholder", { shortcut: composerShortcutText() });
  sendButton.disabled = false;
  sendButton.textContent = busy && hasComposerDraft() ? t("composer.queueButton") : busy ? t("composer.stop") : ">";
  sendButton.classList.toggle("stop", busy && !hasComposerDraft());
  sendButton.classList.toggle("queue", busy && hasComposerDraft());
  renderQueuedComposerList(queuedDrafts);
  form.classList.toggle("composer-busy", busy);
  form.classList.toggle("composer-queued", queuedDrafts.length > 0);
  form.dataset.queuedLabel =
    queuedDrafts.length > 0 ? t("composer.queuedBadge", { text: queuedComposerSummary(queuedDrafts[0]) }) : "";
  renderReplyPreview();
}

function setComposerBusy(sessionId, busy) {
  const key = composerSessionKey(sessionId);
  if (busy) state.sendingBySession[key] = true;
  else delete state.sendingBySession[key];
  updateComposerBusy();
}

function autosizeComposer() {
  input.style.height = "auto";
  input.style.height = `${Math.min(input.scrollHeight, 150)}px`;
}

function renderComposerAttachments() {
  if (!attachmentList) return;
  attachmentList.innerHTML = "";
  attachmentList.hidden = state.composerAttachments.length === 0;
  state.composerAttachments.forEach((attachment) => {
    const chip = document.createElement("div");
    chip.className = `attachment-chip ${attachment.kind === "image" ? "image" : ""}`;
    const preview = document.createElement("span");
    preview.className = "attachment-preview";
    if (attachment.kind === "image") {
      const image = document.createElement("img");
      image.alt = "";
      image.src = attachment.dataUrl;
      preview.append(image);
    } else {
      preview.textContent = "檔";
    }
    const meta = document.createElement("span");
    meta.className = "attachment-meta";
    const name = document.createElement("strong");
    name.textContent = attachment.name;
    const size = document.createElement("small");
    size.textContent = `${attachment.mime || "file"} · ${window.CLItalkUtils.formatBytes(attachment.size)}`;
    meta.append(name, size);
    const remove = document.createElement("button");
    remove.type = "button";
    remove.title = "移除附件";
    remove.textContent = "×";
    remove.addEventListener("click", () => {
      state.composerAttachments = state.composerAttachments.filter((item) => item.id !== attachment.id);
      renderComposerAttachments();
    });
    chip.append(preview, meta, remove);
    attachmentList.append(chip);
  });
  updateComposerBusy();
}

function readFileAsDataUrl(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result || ""));
    reader.onerror = () => reject(reader.error || new Error("file read failed"));
    reader.readAsDataURL(file);
  });
}

function readFileAsText(file) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result || ""));
    reader.onerror = () => reject(reader.error || new Error("file read failed"));
    reader.readAsText(file);
  });
}

function isTextAttachment(file) {
  const type = file.type || "";
  return (
    type.startsWith("text/") ||
    /\.(txt|md|json|csv|log|yaml|yml|toml|xml|html|css|js|ts|tsx|jsx|rs|py|go|java|c|cpp|h|hpp|cs|sh|bat|ps1)$/i.test(file.name)
  );
}

function normalizeClipboardFile(file, index) {
  if (!file) return null;
  if (file.name) return file;
  const mime = file.type || "application/octet-stream";
  const extension = mime.startsWith("image/") ? mime.slice("image/".length).split(/[+;]/)[0] || "png" : "bin";
  try {
    return new File([file], `clipboard-${index + 1}.${extension}`, { type: mime, lastModified: Date.now() });
  } catch {
    return file;
  }
}

function clipboardFiles(event) {
  const clipboard = event.clipboardData;
  if (!clipboard) return [];
  const files = Array.from(clipboard.files || [])
    .map((file, index) => normalizeClipboardFile(file, index))
    .filter(Boolean);
  if (files.length) return files;
  return Array.from(clipboard.items || [])
    .filter((item) => item.kind === "file")
    .map((item, index) => normalizeClipboardFile(item.getAsFile(), index))
    .filter(Boolean);
}

async function addComposerFiles(files) {
  const selected = Array.from(files || []);
  if (!selected.length) return;
  const currentTotal = state.composerAttachments.reduce((sum, item) => sum + item.size, 0);
  let nextTotal = currentTotal;
  const loaded = [];
  for (const file of selected) {
    if (file.size > MAX_ATTACHMENT_BYTES) {
      toast(`${file.name} 超過 ${window.CLItalkUtils.formatBytes(MAX_ATTACHMENT_BYTES)}，未加入`, "err");
      continue;
    }
    if (nextTotal + file.size > MAX_ATTACHMENT_TOTAL_BYTES) {
      toast(`附件總量超過 ${window.CLItalkUtils.formatBytes(MAX_ATTACHMENT_TOTAL_BYTES)}，未加入 ${file.name}`, "err");
      continue;
    }
    try {
      const mime = file.type || "application/octet-stream";
      const kind = mime.startsWith("image/") ? "image" : isTextAttachment(file) ? "text" : "binary";
      const dataUrl = kind === "text" ? "" : await readFileAsDataUrl(file);
      const text = kind === "text" ? await readFileAsText(file) : "";
      loaded.push({
        id: `att_${Date.now()}_${Math.random().toString(16).slice(2)}`,
        name: file.name || "attachment",
        size: file.size,
        mime,
        kind,
        dataUrl,
        text,
      });
      nextTotal += file.size;
    } catch (error) {
      toast(`${file.name} 讀取失敗：${error?.message || error}`, "err");
    }
  }
  if (loaded.length) {
    state.composerAttachments = state.composerAttachments.concat(loaded);
    renderComposerAttachments();
  }
}

function buildAttachmentText(attachments) {
  const inlineAttachments = attachments.filter((attachment) => attachment.kind !== "image");
  if (!inlineAttachments.length) return "";
  const parts = ["\n\n---\n附件："];
  inlineAttachments.forEach((attachment, index) => {
    parts.push(`\n[${index + 1}] ${attachment.name} (${attachment.mime || "file"}, ${window.CLItalkUtils.formatBytes(attachment.size)})`);
    if (attachment.kind === "text") {
      const truncated = attachment.text.length > MAX_TEXT_ATTACHMENT_CHARS;
      const content = truncated ? `${attachment.text.slice(0, MAX_TEXT_ATTACHMENT_CHARS)}\n\n[附件內容已截斷]` : attachment.text;
      parts.push(fencedAttachmentText(content));
      return;
    }
    parts.push("[二進位附件未以 base64 內嵌]");
  });
  return parts.join("\n");
}

function attachmentsForPayload(attachments) {
  return attachments.map((attachment) => ({
    id: attachment.id,
    name: attachment.name,
    size: attachment.size,
    mime: attachment.mime,
    kind: attachment.kind,
    dataUrl: attachment.kind === "image" ? attachment.dataUrl : "",
  }));
}

function fencedAttachmentText(content) {
  const fence = String(content || "").includes("```") ? "````" : "```";
  return `${fence}text\n${content}\n${fence}`;
}

function localAgentEvent(sessionId, kind, text, attachments = []) {
  return {
    id: `local_${Date.now()}_${Math.random().toString(16).slice(2)}`,
    sessionId,
    agentId: kind === "user" ? "user" : "adapter",
    kind,
    text,
    attachments: attachmentsForPayload(attachments),
    timestampMs: Date.now(),
    local: true,
  };
}

function removeLocalAgentEvent(id) {
  state.agentEvents = state.agentEvents.filter((event) => event.id !== id);
}

function removeLocalAgentEvents(ids) {
  const removeIds = new Set(ids.filter(Boolean));
  if (removeIds.size === 0) return;
  state.agentEvents = state.agentEvents.filter((event) => !removeIds.has(event.id));
}

function showSessionError(sessionId, text) {
  if (!sessionId) {
    renderEvent({ kind: "error", text, timestampMs: Date.now() });
    return;
  }
  mergeAgentEvents([localAgentEvent(sessionId, "error", text)]);
  renderStream();
}

async function stopCurrentTurn(sessionId, options = {}) {
  sendButton.disabled = true;
  try {
    const response = await command({
      kind: "message.stop",
      payload: sessionId ? { sessionId } : {},
    });
    if (response.stopped) {
      setComposerBusy(sessionId, false);
      clearLiveStatusForSession(sessionId);
      removeLocalThinkingForSession(sessionId);
      if (response.agentEvent) {
        mergeAgentEvents([response.agentEvent]);
      } else if (sessionId) {
        mergeAgentEvents([localAgentEvent(sessionId, "done", "已取消")]);
      }
      renderStream();
    }
    if (response.stopped || !options.silentIfIdle) {
      toast(response.stopped ? "已取消回覆" : "目前沒有執行中的回覆", response.stopped ? "ok" : "");
    }
  } catch (error) {
    toast(error?.message || "停止失敗", "err");
  } finally {
    sendButton.disabled = false;
    updateComposerBusy();
  }
}

async function command(body) {
  const res = await apiFetch("/api/command", {
    method: "POST",
    headers: { "content-type": "application/json; charset=utf-8" },
    body: JSON.stringify(body),
  });
  if (res.status === 403) {
    toast("連線憑證已更新，請再試一次", "err");
    return { ok: false, error: "連線憑證已更新，請再試一次" };
  }
  return res.json();
}

function showSkeleton(container, count = 3) {
  if (!container) return;
  container.innerHTML = "";
  for (let index = 0; index < count; index += 1) {
    const item = document.createElement("div");
    item.className = "skeleton-card";
    item.setAttribute("aria-hidden", "true");
    container.append(item);
  }
}

async function loadEvents() {
  const showLoading = !state.events.length;
  if (showLoading) showSkeleton(eventsEl, 4);
  const [events, agentEvents, uiRequests] = await Promise.all([
    apiFetch("/api/events").then((res) => res.json()),
    command({ kind: "query", resource: "agentEvents" }).then((res) => res.data || []),
    command({ kind: "query", resource: "uiRequests" }).then((res) => res.data || []),
  ]);
  state.events = Array.isArray(events) ? events : [];
  state.agentEvents = Array.isArray(agentEvents) ? agentEvents.map(normalizeSessionEvent) : [];
  state.uiRequests = Array.isArray(uiRequests) ? uiRequests : [];
  if (showLoading) {
    eventsEl.querySelectorAll(".skeleton-card").forEach((node) => node.remove());
  }
  renderStream();
  renderUiRequests();
}

async function loadUiRequests() {
  const response = await command({ kind: "query", resource: "uiRequests" });
  state.uiRequests = Array.isArray(response.data) ? response.data : [];
  renderUiRequests();
}

async function loadAll() {
  if (!state.tasks.length) showSkeleton(taskListEl, 3);
  const [sessions, tasks, schedules, butlers, systemSubsystems, tools] = await Promise.all([
    apiFetch("/api/sessions?includeArchived=true").then((res) => res.json()),
    apiFetch("/api/tasks?includeArchived=true").then((res) => res.json()),
    apiFetch("/api/schedules?includeArchived=true").then((res) => res.json()),
    apiFetch("/api/butlers").then((res) => res.json()),
    apiFetch("/api/system-subsystems").then((res) => res.json()),
    apiFetch("/api/tools").then((res) => res.json()),
  ]);
  state.sessions = Array.isArray(sessions) ? sessions : [];
  state.tasks = Array.isArray(tasks) ? tasks : [];
  state.schedules = Array.isArray(schedules) ? schedules : [];
  state.butlers = Array.isArray(butlers) ? butlers : [];
  state.systemSubsystems = Array.isArray(systemSubsystems) ? systemSubsystems : [];
  state.tools = Array.isArray(tools) ? tools : [];
  void refreshPrincipals();
  ensureActiveSession();
  renderAll();
}

let sessionReloadTimer = null;
let sessionReloadInFlight = false;
let sessionReloadPending = false;
function eventTouchesSessions(kind) {
  if (typeof kind !== "string" || !kind) return false;
  return kind === "discord.inbound" || kind === "message.send" || kind.includes("session");
}

function scheduleSessionReload() {
  if (sessionReloadTimer) return;
  sessionReloadTimer = window.setTimeout(async () => {
    sessionReloadTimer = null;
    if (sessionReloadInFlight) {
      sessionReloadPending = true;
      return;
    }
    sessionReloadInFlight = true;
    try {
      await loadAll();
    } catch (error) {
      console.warn("session reload failed", error);
    } finally {
      sessionReloadInFlight = false;
      if (sessionReloadPending) {
        sessionReloadPending = false;
        scheduleSessionReload();
      }
    }
  }, 600);
}

function ensureActiveSession() {
  if (!state.activeSessionId) {
    state.activeSessionId = window.CLItalkUtils.loadStoredString(ACTIVE_SESSION_KEY) || null;
  }
  const visited = new Set();
  while (state.activeSessionId && !visited.has(state.activeSessionId)) {
    visited.add(state.activeSessionId);
    const selected = state.sessions.find((session) => session.id === state.activeSessionId);
    if (selected?.status !== "archived") break;
    const successor = state.sessions.find((session) => session.failoverPredecessorId === selected.id);
    if (!successor) break;
    state.activeSessionId = successor.id;
  }
  if (
    state.activeSessionId &&
    state.sessions.some((session) => session.id === state.activeSessionId && session.status !== "archived")
  ) {
    return;
  }
  if (!state.activeSessionId) {
    const storedSessionId = window.CLItalkUtils.loadStoredString(ACTIVE_SESSION_KEY);
    if (storedSessionId) {
      const restored = state.sessions.some(
        (session) => session.id === storedSessionId && session.status !== "archived"
      );
      if (restored) {
        state.activeSessionId = storedSessionId;
        scrollSessionCardIntoView(storedSessionId);
        return;
      }
      saveStoredString(ACTIVE_SESSION_KEY, null);
    }
  }
  const butlerSession = state.sessions.find((session) => session.kind === "butler" && session.status !== "archived");
  const anyActiveSession = state.sessions.find((session) => session.status !== "archived");
  state.activeSessionId = (butlerSession || anyActiveSession || {}).id || null;
}

function renderAll() {
  persistActiveSelection();
  renderAgentSessions();
  renderTasks();
  renderPills();
  renderQuotaPill();
  renderStream();
  renderUiRequests();
  updateComposerBusy();
}




function activeSessionForButler(butler) {
  if (!butler?.id) return null;
  return (
    state.sessions
      .filter((session) => {
        if (session.status === "archived") return false;
        if (butler.id === SYSTEM_BUTLER_ID && session.subsystem) return false;
        return session.rootAgentId === butler.id;
      })
      .sort((left, right) => Number(right.createdAt || 0) - Number(left.createdAt || 0))[0] || null
  );
}

function systemSubsystems() {
  const fromState = Array.isArray(state.systemSubsystems) ? state.systemSubsystems : [];
  if (fromState.length) return fromState;
  return [
    { id: "discord", label: "Discord", internalButlerId: DISCORD_SUBSYSTEM_BUTLER_ID, sessionRootAgentId: DISCORD_SUBSYSTEM_BUTLER_ID },
    { id: "backend", label: "Backend", sessionRootAgentId: SYSTEM_BUTLER_ID },
    { id: "provider", label: "Provider", sessionRootAgentId: SYSTEM_BUTLER_ID },
    { id: "scheduler", label: "Scheduler", sessionRootAgentId: SYSTEM_BUTLER_ID },
    { id: "memory", label: "Memory", sessionRootAgentId: SYSTEM_BUTLER_ID },
  ];
}

function subsystemForSession(session) {
  if (!session) return null;
  if (session.subsystem) return systemSubsystems().find((item) => item.id === session.subsystem) || null;
  if (session.rootAgentId === DISCORD_SUBSYSTEM_BUTLER_ID) {
    return systemSubsystems().find((item) => item.id === "discord") || null;
  }
  return null;
}

function subsystemForAgent(agentId) {
  if (!agentId) return null;
  return systemSubsystems().find((item) => item.internalButlerId === agentId) || null;
}

function subsystemDisplayName(subsystem) {
  return subsystem ? `系統管家 / ${subsystem.label || subsystem.id}` : "系統管家";
}



function isButlerManagedSession(session) {
  if (!session?.rootAgentId) return false;
  return state.butlers.some((butler) => butler.id === session.rootAgentId);
}

async function selectSession(sessionId) {
  const session = state.sessions.find((item) => item.id === sessionId);
  if (!session) {
    toast("找不到 session，重新整理狀態中", "err");
    await loadAll();
    return;
  }
  state.activeSessionId = session.id;
  persistActiveSelection();
  renderAll();
}

function normalizePath(path) {
  return String(path || "").replace(/[\\/]+$/, "").replace(/\\/g, "/").toLowerCase();
}











async function scheduleBackendRebuildRestart(options = {}) {
  const button = options.button || null;
  if (button) button.disabled = true;
  try {
    const payload = {};
    if (options.reason) payload.reason = options.reason;
    const response = await command({ kind: "backend.rebuildRestart", payload, confirm: true });
    if (response.ok) {
      toast(t("settings.backendRebuildStarted"), "ok");
      setTimeout(() => window.location.reload(), 12000);
      return true;
    }
    toast(response.error || t("settings.backendRebuildFailed"), "err");
  } catch (error) {
    toast(error?.message || t("settings.backendRebuildFailed"), "err");
  } finally {
    if (button) button.disabled = false;
  }
  return false;
}




async function copyText(text) {
  if (navigator.clipboard?.writeText) {
    await navigator.clipboard.writeText(text);
    return;
  }
  const ta = document.createElement("textarea");
  ta.value = text;
  document.body.appendChild(ta);
  ta.select();
  document.execCommand("copy");
  document.body.removeChild(ta);
}









function renderSessionRow(session) {
  const row = document.createElement("div");
  row.tabIndex = 0;
  row.setAttribute("role", "button");
  row.className = `session-card ${session.status === "archived" ? "archived" : ""} ${
    session.id === state.activeSessionId ? "active" : ""
  }`;
  row.innerHTML = `
    <div class="session-card-row1">
      <span class="session-card-activity"></span>
      <span class="session-card-actions">
        <button class="session-card-action" type="button" aria-label="封存 session"></button>
      </span>
    </div>
    <div class="session-card-row2">
      <span class="session-card-name-wrap">
        <span class="session-card-provider"></span>
        <span class="session-card-name"></span>
      </span>
      <span class="session-card-row2-actions"></span>
    </div>
    <span class="session-card-main">
      <span class="session-card-statusrow">
        <span class="session-card-meta"></span>
        <span class="session-card-statusend"></span>
      </span>
    </span>
  `;
  const providerBadge = row.querySelector(".session-card-provider");
  providerBadge.textContent = session.provider === "codex" ? "◈" : "◆";
  providerBadge.title = session.provider === "codex" ? "Codex" : "Claude";
  row.querySelector(".session-card-name").textContent = session.name || "未命名";
  row.querySelector(".session-card-meta").textContent = sessionCardStatusText(session);
  const action = row.querySelector(".session-card-action");
  action.textContent = session.status === "archived" ? "" : "×";
  action.title = "封存 session";
  action.hidden = session.status === "archived";
  action.addEventListener("click", async (event) => {
    event.preventDefault();
    event.stopPropagation();
    if (session.status !== "archived") openArchiveSessionModal(session);
  });
  row.addEventListener("click", (event) => {
    event.stopPropagation();
    if (event.target.closest(".session-card-action")) {
      if (session.status !== "archived") openArchiveSessionModal(session);
      return;
    }
    activateSession(session);
  });
  row.addEventListener("keydown", (event) => {
    if (event.target.closest(".session-card-action")) return;
    if (event.key !== "Enter" && event.key !== " ") return;
    event.preventDefault();
    activateSession(session);
  });
  row.setAttribute("data-session-id", session.id);
  applySessionLiveBadge(row, session.id);
  addSessionModelMenu(row, session);
  appendSessionActivityMeta(row, session);
  return row;
}

// 進入該 session。
async function activateSession(session) {
  await selectSession(session.id);
}

function openArchiveSessionModal(session) {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const info = document.createElement("section");
  info.className = "settings-section";
  info.innerHTML = `
    <h3>關閉 Session</h3>
    <p class="modal-empty">關閉前會先停止目前回合，接著自動新增一則摘要，並用摘要重命名這個 session，方便之後在封存清單查詢。</p>
    <div class="settings-info-row"><span class="settings-info-key">目前標題</span><span class="settings-info-val"></span></div>
    <div class="settings-info-row"><span class="settings-info-key">供應商</span><span class="settings-info-val"></span></div>
  `;
  const values = info.querySelectorAll(".settings-info-val");
  values[0].textContent = session.name || "未命名 session";
  values[1].textContent = session.provider || "claude";
  body.append(info);

  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = "取消";
  const confirm = document.createElement("button");
  confirm.type = "button";
  confirm.className = "danger";
  confirm.textContent = "關閉並摘要";
  cancel.addEventListener("click", closeModal);
  confirm.addEventListener("click", async () => {
    confirm.disabled = true;
    confirm.textContent = "關閉中...";
    await archiveSession(session.id);
    closeModal();
  });
  actions.append(cancel, confirm);
  body.append(actions);
  showModal("確認封存 session", body);
}

async function archiveSession(sessionId) {
  await stopCurrentTurn(sessionId, { silentIfIdle: true });
  const response = await command({ kind: "session.archive", id: sessionId, confirm: true });
  if (!response.ok) {
    renderEvent({ kind: "error", text: response.error || "封存 session 失敗", timestampMs: Date.now() });
    return;
  }
  if (response.summary) toast("已關閉 session 並新增摘要", "ok");
  if (response.ok && state.activeSessionId === sessionId) {
    state.activeSessionId = null;
    clearLiveStatusForSession(sessionId);
    state.agentEvents = state.agentEvents.filter((event) => !(event.streaming && event.sessionId === sessionId));
  }
  await loadAll();
  await loadEvents();
  renderAll();
}






function renderToolPickList(title, tools, picked) {
  const section = document.createElement("section");
  section.className = "settings-section";
  const head = document.createElement("h3");
  head.textContent = title;
  section.append(head);
  if (!tools.length) {
    const empty = document.createElement("p");
    empty.className = "modal-empty";
    empty.textContent = "無可用項目";
    section.append(empty);
    return section;
  }
  tools.forEach((tool) => {
    const row = document.createElement("label");
    row.className = "pick-row";
    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.checked = picked.has(tool.name);
    checkbox.disabled = !tool.available;
    checkbox.addEventListener("change", () => {
      if (checkbox.checked) picked.add(tool.name);
      else picked.delete(tool.name);
    });
    const text = document.createElement("span");
    text.innerHTML = `<strong></strong><small></small>`;
    text.querySelector("strong").textContent = tool.name || "tool";
    text.querySelector("small").textContent = `${tool.kind || "tool"} / ${tool.available ? "available" : "missing"}`;
    row.append(checkbox, text);
    section.append(row);
  });
  return section;
}


















// 「全新重置」鈕（🧹）：送 session.freshReset 讓後端清掉對話綁定並於下次啟動時開全新對話。
// container 為要 append 的容器；getSessionId 回傳該 session 的 id；已存在時不重複插入。
function appendFreshResetButton(container, getSessionId) {
  if (!container) return;
  if (container.querySelector(".session-fresh-reset")) return;
  const fresh = document.createElement("button");
  fresh.type = "button";
  fresh.className = "discord-session-reset session-fresh-reset";
  fresh.title =
    "全新重置：丟掉膨脹的舊對話、開一段全新小對話（協作脈絡靠 CliTalkAgent 記憶＋TALK.md 自動復原）。回訊變慢/卡頓時用。";
  fresh.setAttribute("aria-label", "全新重置（開全新對話）");
  fresh.textContent = "🧹";
  const stop = (event) => event.stopPropagation();
  fresh.addEventListener("mousedown", stop);
  fresh.addEventListener("keydown", stop);
  fresh.addEventListener("click", async (event) => {
    event.preventDefault();
    event.stopPropagation();
    const sessionId = typeof getSessionId === "function" ? getSessionId() : getSessionId;
    if (!sessionId) {
      toast("找不到 session id，無法全新重置", "err");
      return;
    }
    const ok = window.confirm(
      "全新重置：這會清掉目前這段（膨脹的）對話、開一段全新小對話。\n" +
        "舊對話不會重新載回——協作脈絡會由 CliTalkAgent 記憶＋TALK.md 自動復原。\n\n確定要全新重置嗎？",
    );
    if (!ok) return;
    try {
      const response = await command({
        kind: "session.freshReset",
        payload: { sessionId },
      });
      if (response && response.ok) {
        toast("已送出全新重置，該 session 下次被使用時會以全新對話重生", "ok");
        await loadAll();
      } else {
        toast((response && response.error) || "全新重置失敗", "err");
      }
    } catch (err) {
      toast("全新重置失敗", "err");
    }
  });
  container.append(fresh);
}

// 在 session 區塊標頭加上 ↻ 重置鈕（重接該 session 的事件串流）與 🧹 全新重置鈕；session 為空或已存在時不插入。
function appendSessionHeaderReset(headEl, session) {
  if (!headEl || !session) return;
  if (session.status === "archived") return;
  if (headEl.querySelector(".discord-session-reset")) return;
  const reset = document.createElement("button");
  reset.type = "button";
  reset.className = "discord-session-reset";
  reset.title = "重新接上 session 事件串流";
  reset.setAttribute("aria-label", "重新接上 session 事件串流");
  reset.textContent = "↻";
  reset.addEventListener("click", async (event) => {
    event.preventDefault();
    event.stopPropagation();
    await reconnectSessionStream(session);
  });
  const actions = headEl.querySelector(".butler-sessions-actions");
  const target = actions || headEl;
  target.append(reset);
  appendFreshResetButton(target, () => session.id);
}

function sessionModelChoices(session, current) {
  if (session.provider !== "codex") return window.CLItalkModels.sessionChoices();
  const choices = [{ value: "", label: "預設" }];
  if (current) choices.push({ value: current, label: current });
  choices.push({ value: "__custom__", label: "自訂 Codex model ID…" });
  return choices;
}
function addSessionModelMenu(row, session) {
  if (session.status === "archived") return;
  if (row.querySelector(".session-card-model")) return;
  const actions =
    row.querySelector(".session-card-row2-actions") ||
    row.querySelector(".session-card-actions");
  const container = actions || row;
  const select = document.createElement("select");
  select.className = "session-card-model";
  select.title = "選擇此 session 的模型";
  select.setAttribute("aria-label", "選擇此 session 的模型");
  const current = (state.sessionModels && state.sessionModels[session.id]) || "";
  const choices = sessionModelChoices(session, current);
  for (const choice of choices) {
    const option = document.createElement("option");
    option.value = choice.value;
    option.textContent = choice.label;
    if (choice.value === current) option.selected = true;
    select.append(option);
  }
  const stop = (event) => event.stopPropagation();
  select.addEventListener("click", stop);
  select.addEventListener("mousedown", stop);
  select.addEventListener("keydown", stop);
  select.addEventListener("change", async (event) => {
    event.stopPropagation();
    const previous = current;
    let model = select.value;
    if (model === "__custom__") {
      const entered = window.prompt("輸入 Codex model ID（例如 gpt-5.2-codex）", current);
      if (entered == null) {
        renderAll();
        return;
      }
      model = entered.trim();
    }
    await setSessionModel(session, model, previous);
  });
  container.append(select);
  if (session.provider !== "codex") {
    const reset = document.createElement("button");
    reset.type = "button";
    reset.className = "discord-session-reset";
    reset.title = "重置此 session（重啟它的對話行程，對話會接續）";
    reset.setAttribute("aria-label", "重置此 session");
    reset.textContent = "↻";
    const stopReset = (event) => event.stopPropagation();
    reset.addEventListener("mousedown", stopReset);
    reset.addEventListener("keydown", stopReset);
    reset.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
      confirmResetSession(session);
    });
    container.append(reset);
  }
  appendFreshResetButton(container, () => session.id);
}

// 重置確認框；確認後呼叫 reconnectSessionStream。
function confirmResetSession(session) {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const info = document.createElement("section");
  info.className = "settings-section";
  const heading = document.createElement("h3");
  heading.textContent = "重置 session";
  const desc = document.createElement("p");
  desc.className = "modal-empty";
  desc.textContent = `確定要重置「${
    session.name || "此 session"
  }」？會重啟它的對話行程（接回原本的對話，不會清空歷史）。`;
  info.append(heading, desc);
  body.append(info);
  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = "取消";
  cancel.addEventListener("click", closeModal);
  const confirm = document.createElement("button");
  confirm.type = "button";
  confirm.className = "danger";
  confirm.textContent = "重置";
  confirm.addEventListener("click", async () => {
    confirm.disabled = true;
    confirm.textContent = "重置中...";
    closeModal();
    try {
      await reconnectSessionStream(session);
    } catch (err) {
      toast("重置 session 失敗", "err");
    }
  });
  actions.append(cancel, confirm);
  body.append(actions);
  showModal("確認重置 session", body);
}

// 送 session.setModel 命令；model 空字串表示清除覆寫回預設。成功用回傳的 sessionModels 重繪。
async function setSessionModel(session, model, previous) {
  const response = await command({
    kind: "session.setModel",
    id: session.id,
    payload: { model },
  });
  if (!response || !response.ok) {
    toast(response && response.error ? response.error : "切換模型失敗", "error");
    renderAll();
    return;
  }
  if (response.sessionModels && typeof response.sessionModels === "object") {
    state.sessionModels = response.sessionModels;
  } else if (model) {
    state.sessionModels[session.id] = model;
  } else {
    delete state.sessionModels[session.id];
  }
  const label = model || "預設";
  toast(`已切換 ${session.name || "session"} → ${label}`, "ok");
  renderAll();
}

// 重接 session 的事件串流：先切到該 session，再重連 /ws/stream 並重載對話紀錄。
async function reconnectSessionStream(session) {
  await activateSession(session);
  const view = state.centralStream || setupCentralStream();
  if (view && view.handle) {
    if (typeof view.handle.reconnect === "function") view.handle.reconnect(session.id);
    else view.handle.connect(session.id);
    state.transcriptLoadedFor = null;
    loadSessionTranscript(session.id);
    toast("已重新接上事件串流", "ok");
  }
  renderAll();
}

const AGENT_USERS_EXPANDED_KEY = "clitalk-rust.agentUsersExpanded";
const expandedAgentUsers = window.CLItalkUtils.loadSet(AGENT_USERS_EXPANDED_KEY);

// rootAgentId → {platform, userId, key}；非平台使用者 session 回 null。
function platformUserKeyFromRootAgentId(rootAgentId, name) {
  if (typeof rootAgentId !== "string") return null;
  if (rootAgentId.startsWith("discord_user_")) {
    const userId =
      rootAgentId.slice("discord_user_".length) ||
      (name || "").replace(/^Discord 使用者\s*/, "").trim() ||
      "未知";
    return { platform: "discord", userId, key: `discord:${userId}` };
  }
  if (rootAgentId.startsWith("telegram_user_")) {
    const userId =
      rootAgentId.slice("telegram_user_".length) ||
      (name || "").replace(/^Telegram 使用者\s*/, "").trim() ||
      "未知";
    return { platform: "telegram", userId, key: `telegram:${userId}` };
  }
  if (rootAgentId.startsWith("tool_")) {
    const userId = rootAgentId.split("_").slice(2).join("_") || "未知";
    return { platform: "discord", userId, key: `discord:${userId}` };
  }
  return null;
}

// 是否為工具 agent session。
function isToolAgentSession(session) {
  return typeof session?.rootAgentId === "string" && session.rootAgentId.startsWith("tool_");
}

// 是否為系統側 session。
function isSystemAgentSession(session) {
  if (!session) return false;
  if (session.subsystem) return true;
  return typeof session.rootAgentId === "string" && session.rootAgentId.startsWith("butler_");
}

// 回傳面板要呈現的 session：未封存，依建立時間由新到舊排序。
function agentPanelSessions() {
  return state.sessions
    .filter((session) => session.status !== "archived")
    .sort((left, right) => Number(right.createdAt || 0) - Number(left.createdAt || 0));
}

function renderAgentSessions() {
  const panel = el("agentSessionPanel");
  if (!panel) return;
  panel.innerHTML = "";
  const sessions = agentPanelSessions();
  const countEl = el("agentSessionCount");
  if (countEl) countEl.textContent = String(sessions.length);
  const emptyEl = el("agentSessionEmpty");
  if (emptyEl) emptyEl.hidden = sessions.length > 0;
  if (!sessions.length) return;

  const groups = new Map();
  const systemSessions = [];
  const otherSessions = [];
  sessions.forEach((session) => {
    const info = platformUserKeyFromRootAgentId(session.rootAgentId, session.name);
    if (info) {
      const groupKey = (state.principalByIdentity || {})[info.key] || info.key;
      if (!groups.has(groupKey)) {
        groups.set(groupKey, { info, groupKey, userSessions: [], platforms: new Set() });
      }
      const group = groups.get(groupKey);
      group.userSessions.push(session);
      group.platforms.add(info.platform);
      return;
    }
    if (isSystemAgentSession(session)) systemSessions.push(session);
    else otherSessions.push(session);
  });

  const list = document.createElement("div");
  list.className = "discord-user-list";
  groups.forEach(({ info, groupKey, userSessions, platforms }) => {
    list.append(renderAgentUserCard(info, groupKey, userSessions, platforms));
  });
  if (systemSessions.length) {
    list.append(
      renderAgentGroupCard({
        key: "system",
        cardClass: "platform-user-system system-butler-card",
        glyphClass: "system-glyph",
        title: "系統管家",
        titleTip: "系統管家與子系統 session",
        badgeText: "管家",
        badgeClass: "activity-badge-butler",
        badgeTip: "系統管家",
        sessions: systemSessions,
        hideArchive: true,
        personaAgentId: SYSTEM_BUTLER_ID,
      }),
    );
  }
  if (otherSessions.length) {
    list.append(
      renderAgentGroupCard({
        key: "other",
        cardClass: "platform-user-other",
        glyphClass: "other-glyph",
        title: "其他 session",
        titleTip: "未歸屬到成員或系統的 session",
        badgeText: "其他",
        badgeClass: "activity-badge-web",
        badgeTip: "其他 session",
        sessions: otherSessions,
      }),
    );
  }
  panel.append(list);
}

// 單一使用者的卡片：標頭顯示暱稱與所屬平台徽章（跨平台並列）。
function renderAgentUserCard(info, groupKey, userSessions, platforms) {
  const key = groupKey || info.key;
  const platformList = Array.from(platforms || [info.platform]);
  const defaultNamePattern = /^(?:Telegram|Discord) 使用者\s/;
  const nicknames = [];
  userSessions
    .filter((session) => !isToolAgentSession(session))
    .forEach((session) => {
      const name = typeof session.name === "string" ? session.name.trim() : "";
      if (!name || defaultNamePattern.test(name)) return;
      if (!nicknames.includes(name)) nicknames.push(name);
    });
  const nickname = nicknames.slice(0, 3).join(" · ");
  const isTelegram = info.platform === "telegram";
  const fallbackLabel = isTelegram ? `Telegram-USER · ${info.userId}` : `Discord-USER · ${info.userId}`;
  const badgeText = platformList.map((platform) => activityPlatformMeta(platform).label).join("·");
  const badgeTip = platformList.map((platform) => activityPlatformMeta(platform).title).join(" / ");
  const mainSession = userSessions.find((session) => !isToolAgentSession(session)) || userSessions[0];
  return renderAgentGroupCard({
    key,
    cardClass: `platform-user-${info.platform}`,
    glyphClass: "",
    title: nickname || fallbackLabel,
    titleTip: `${activityPlatformMeta(info.platform).title} 使用者 ${info.userId}`,
    badgeText: badgeText || "使用者",
    badgeClass: platformList.length === 1 ? `activity-badge-${platformList[0]}` : "activity-badge-user",
    badgeTip: badgeTip || "使用者（可跨平台）",
    sessions: userSessions,
    mainSession,
    hideArchive: true,
  });
}

// 共用卡片：標頭含展開箭頭、標題、平台徽章與 session 計數，點標頭切到主 session；展開後顯示 SESSION 子區塊。
function renderAgentGroupCard(opts) {
  const sessions = opts.sessions || [];
  const expanded = expandedAgentUsers.has(opts.key);
  const activeInGroup = sessions.some((session) => session.id === state.activeSessionId);
  const card = document.createElement("article");
  card.className = `discord-user-item ${opts.cardClass || ""} ${expanded ? "expanded" : ""} ${
    activeInGroup ? "active" : ""
  }`;
  card.dataset.agentGroupKey = opts.key;
  card.innerHTML = `
    <div class="discord-user-head" role="button" tabindex="0">
      <button class="discord-user-caret" type="button" title="展開或收合 session">▶</button>
      <span class="discord-session-glyph" aria-hidden="true"></span>
      <span class="discord-user-title"></span>
      <span class="activity-badge"></span>
      <span class="discord-user-count"></span>
      <button class="discord-user-persona" type="button">☰</button>
    </div>
    <div class="discord-user-slot"></div>
  `;
  const glyph = card.querySelector(".discord-session-glyph");
  if (opts.glyphClass) glyph.classList.add(opts.glyphClass);
  const title = card.querySelector(".discord-user-title");
  title.textContent = opts.title;
  title.title = opts.titleTip || opts.title;
  const badge = card.querySelector(".activity-badge");
  badge.classList.add(opts.badgeClass || "activity-badge-user");
  badge.textContent = opts.badgeText || "";
  badge.title = opts.badgeTip || "";
  card.querySelector(".discord-user-count").textContent = String(sessions.length);

  const toggle = () => {
    if (expanded) expandedAgentUsers.delete(opts.key);
    else expandedAgentUsers.add(opts.key);
    window.CLItalkUtils.saveSet(AGENT_USERS_EXPANDED_KEY, expandedAgentUsers);
    renderAgentSessions();
  };
  const enterMain = () => {
    const target = opts.mainSession || sessions[0];
    if (target) activateSession(target);
  };
  const caret = card.querySelector(".discord-user-caret");
  const head = card.querySelector(".discord-user-head");
  caret.addEventListener("click", (event) => {
    event.preventDefault();
    event.stopPropagation();
    toggle();
  });
  head.addEventListener("click", (event) => {
    event.stopPropagation();
    if (event.target.closest(".discord-user-caret")) return;
    if (event.target.closest(".discord-user-persona")) return;
    enterMain();
  });
  head.addEventListener("keydown", (event) => {
    if (event.key !== "Enter" && event.key !== " ") return;
    if (event.target.closest(".discord-user-persona")) return;
    event.preventDefault();
    if (event.target.closest(".discord-user-caret")) {
      toggle();
      return;
    }
    enterMain();
  });
  const personaAgentId = personaAgentIdForCard(opts);
  const personaButton = card.querySelector(".discord-user-persona");
  if (personaAgentId) {
    personaButton.title = t("persona.buttonTip");
    personaButton.setAttribute("aria-label", `${t("persona.button")} · ${opts.title}`);
    personaButton.addEventListener("click", (event) => {
      event.preventDefault();
      event.stopPropagation();
      void openPersonaModal(personaAgentId, opts.title);
    });
  } else {
    personaButton.hidden = true;
  }
  if (expanded) card.querySelector(".discord-user-slot").append(renderAgentSessionBlock(sessions, opts));
  return card;
}

// 展開後的 SESSION 子區塊，列出各 session 列。
function renderAgentSessionBlock(sessions, opts) {
  const block = document.createElement("div");
  block.className = "butler-sessions discord-user-sessions";
  block.innerHTML = `
    <div class="butler-sessions-head">
      <span class="butler-sessions-toggle" role="presentation">
        <span>SESSION</span>
        <span class="butler-sessions-count"></span>
      </span>
      <div class="butler-sessions-actions"></div>
    </div>
    <div class="butler-sessions-list"></div>
  `;
  block.querySelector(".butler-sessions-count").textContent = String(sessions.length);
  const list = block.querySelector(".butler-sessions-list");
  const ordered = [...sessions].sort(
    (left, right) => Number(isToolAgentSession(left)) - Number(isToolAgentSession(right)),
  );
  ordered.forEach((session) => {
    const row = renderSessionRow(session);
    if (isToolAgentSession(session)) {
      row.classList.add("tool-agent-session");
      const name = row.querySelector(".session-card-name");
      if (name && !name.textContent.startsWith("🔧")) name.textContent = `🔧 ${name.textContent}`;
    }
    if (opts?.hideArchive) {
      const action = row.querySelector(".session-card-action");
      if (action) action.remove();
    }
    list.append(row);
  });
  appendSessionHeaderReset(block.querySelector(".butler-sessions-head"), ordered[0]);
  return block;
}

// 卡片對應的 agent workspace id：優先用呼叫端指定的 personaAgentId，否則取主 session 的 rootAgentId。
function personaAgentIdForCard(opts) {
  const explicit = typeof opts.personaAgentId === "string" ? opts.personaAgentId.trim() : "";
  if (explicit) return explicit;
  const main = opts.mainSession || (opts.sessions || [])[0];
  const id = main && typeof main.rootAgentId === "string" ? main.rootAgentId.trim() : "";
  return id;
}

// 回傳 <dataDir>/agents/<agentId>/CLAUDE.md 路徑；id 中非 [A-Za-z0-9_-] 的字元換成 '_'。
function personaFilePath(agentId) {
  const dataDir = typeof state.dataDir === "string" ? state.dataDir.trim() : "";
  if (!dataDir || !agentId) return "";
  const separator = dataDir.includes("\\") ? "\\" : "/";
  const base = dataDir.replace(/[\\/]+$/, "");
  const safeId = String(agentId).replace(/[^A-Za-z0-9_-]/g, "_");
  return [base, "agents", safeId, "CLAUDE.md"].join(separator);
}

// 移除 Windows 路徑的 \\?\ 前綴（僅供顯示）。
function personaDisplayPath(path) {
  return typeof path === "string" ? path.replace(/^\\\\\?\\/, "") : "";
}

// 把換行正規化為 LF 以便比對。
function personaNormalizeNewlines(text) {
  return String(text == null ? "" : text).replace(/\r\n/g, "\n");
}

// 確保 state.dataDir 已載入；未載入時向 /api/config 取得。
async function ensurePersonaDataDir() {
  if (typeof state.dataDir === "string" && state.dataDir.trim()) return state.dataDir;
  try {
    const data = await apiFetch("/api/config").then((res) => res.json());
    state.dataDir = (data && data.config && data.config.dataDir) || null;
  } catch {
    state.dataDir = null;
  }
  return state.dataDir;
}

async function openPersonaModal(agentId, label) {
  if (!agentId) {
    toast(t("persona.noAgent"), "err");
    return;
  }
  await ensurePersonaDataDir();
  const path = personaFilePath(agentId);
  if (!path) {
    toast(t("persona.unavailable"), "err");
    return;
  }

  const body = document.createElement("div");
  body.className = "settings-stack";
  const section = document.createElement("section");
  section.className = "settings-section persona-section";
  const heading = document.createElement("h3");
  heading.textContent = t("persona.section");
  const desc = document.createElement("p");
  desc.className = "settings-section-desc";
  desc.textContent = t("persona.desc");
  section.append(heading, desc);

  const pathField = document.createElement("input");
  pathField.className = "modal-input persona-path";
  pathField.readOnly = true;
  pathField.spellcheck = false;
  pathField.value = path;

  const editor = document.createElement("textarea");
  editor.className = "persona-editor";
  editor.spellcheck = false;
  editor.disabled = true;
  editor.value = "";

  section.append(makeField(t("persona.pathLabel"), pathField), makeField(t("persona.contentLabel"), editor));

  const status = document.createElement("p");
  status.className = "persona-status";

  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const reload = document.createElement("button");
  reload.type = "button";
  reload.textContent = t("persona.reload");
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = t("common.cancel");
  const save = document.createElement("button");
  save.type = "button";
  save.className = "primary";
  save.textContent = t("common.save");
  actions.append(reload, cancel, save);
  body.append(section, status, actions);

  const setStatus = (text, kind = "") => {
    status.textContent = text || "";
    status.className = `persona-status${kind ? ` ${kind}` : ""}`;
  };

  const loadPersona = async (announce = false) => {
    reload.disabled = true;
    save.disabled = true;
    setStatus(t("persona.loading"));
    const response = await command({ kind: "file.read", payload: { path } });
    reload.disabled = false;
    if (!response || !response.ok || !response.file) {
      const message = t("persona.loadFailed", { error: (response && response.error) || "unknown" });
      setStatus(message, "is-error");
      toast(message, "err");
      return false;
    }
    editor.value = personaNormalizeNewlines(response.file.content);
    editor.disabled = false;
    save.disabled = false;
    pathField.value = personaDisplayPath(response.file.path) || path;
    setStatus("");
    if (announce) toast(t("persona.reloaded"), "ok");
    return true;
  };

  reload.addEventListener("click", () => {
    void loadPersona(true);
  });
  cancel.addEventListener("click", () => closeModal());
  save.addEventListener("click", async () => {
    const content = personaNormalizeNewlines(editor.value);
    if (!content.trim()) {
      toast(t("persona.empty"), "err");
      return;
    }
    save.disabled = true;
    reload.disabled = true;
    setStatus(t("persona.saving"));
    const written = await command({ kind: "file.write", payload: { path, content }, confirm: true });
    if (!written || !written.ok) {
      const message = t("persona.saveFailed", { error: (written && written.error) || "unknown" });
      setStatus(message, "is-error");
      toast(message, "err");
      save.disabled = false;
      reload.disabled = false;
      return;
    }
    const verify = await command({ kind: "file.read", payload: { path } });
    const landed = !!(verify && verify.ok && verify.file && personaNormalizeNewlines(verify.file.content) === content);
    save.disabled = false;
    reload.disabled = false;
    if (!landed) {
      setStatus(t("persona.verifyFailed"), "is-error");
      toast(t("persona.verifyFailed"), "err");
      return;
    }
    setStatus(t("persona.saved"), "is-ok");
    toast(t("persona.saved"), "ok");
  });

  showModal(t("persona.title", { name: label || agentId }), body);
  await loadPersona(false);
}

function renderTasks() {
  const tasks = state.showArchivedTasks ? state.tasks : state.tasks.filter((task) => task.status !== "archived");
  const archivedCount = state.tasks.filter((task) => task.status === "archived").length;
  el("taskCount").textContent = tasks.length;
  taskArchivedToggle.textContent = state.showArchivedTasks ? "隱藏封存" : `封存 ${archivedCount}`;
  taskArchivedToggle.classList.toggle("active", state.showArchivedTasks);
  el("taskEmpty").hidden = tasks.length > 0;
  taskListEl.innerHTML = "";
  tasks.slice().reverse().slice(0, 14).forEach((task) => {
    const row = document.createElement("article");
    row.className = `task-row task-${task.status || "pending"} task-kind-${task.kind || "chore"}`;
    row.innerHTML = `<span class="task-title"></span><span class="task-meta"></span>`;
    row.querySelector(".task-title").textContent = task.title || "未命名任務";
    row.querySelector(".task-meta").textContent = `${task.kind || "chore"} / ${taskStatusLabel(task.status)}`;
    row.addEventListener("click", () => openTaskDetail(task));
    taskListEl.append(row);
  });
}

function taskStatusLabel(status) {
  return ({
    pending: "待執行",
    in_progress: "執行中",
    waiting: "等待",
    blocked: "阻塞",
    review: "審查",
    failed: "失敗",
    done: "完成",
    archived: "封存",
  })[status || "pending"] || status || "pending";
}

function openTaskCreateModal() {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const title = document.createElement("input");
  title.className = "modal-input";
  title.placeholder = "任務標題";
  const description = document.createElement("textarea");
  description.className = "persona-editor";
  description.placeholder = "任務說明";
  const kind = document.createElement("select");
  kind.className = "modal-input";
  [
    ["chore", "一般任務"],
    ["persistent", "持續型任務"],
  ].forEach(([value, label]) => {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    kind.append(option);
  });
  body.append(makeField("標題", title), makeField("類型", kind), makeField("說明", description));
  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = "取消";
  const save = document.createElement("button");
  save.type = "button";
  save.className = "primary";
  save.textContent = "建立";
  actions.append(cancel, save);
  body.append(actions);
  cancel.addEventListener("click", closeModal);
  save.addEventListener("click", async () => {
    const response = await command({
      kind: "task.create",
      payload: {
        title: title.value,
        description: description.value,
        kind: kind.value,
      },
    });
    if (response.ok) {
      toast("已建立任務", "ok");
      closeModal();
      await loadAll();
    } else {
      toast(response.error || "建立任務失敗", "err");
    }
  });
  showModal("新增任務", body);
  setTimeout(() => title.focus(), 30);
}

function openTaskDetail(task) {
  const body = document.createElement("div");
  body.className = "settings-stack";
  body.append(
    settingsSection("任務資訊", [
      ["標題", task.title || ""],
      ["狀態", task.status || ""],
      ["類型", task.kind || ""],
      ["Session", task.sessionId || "未指定"],
      ["說明", task.description || ""],
      ["摘要", task.summary || ""],
    ]),
  );
  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const close = document.createElement("button");
  close.type = "button";
  close.textContent = "關閉";
  const run = document.createElement("button");
  run.type = "button";
  run.textContent = "排入執行";
  const waiting = document.createElement("button");
  waiting.type = "button";
  waiting.textContent = "標記等待";
  const blocked = document.createElement("button");
  blocked.type = "button";
  blocked.textContent = "標記阻塞";
  const review = document.createElement("button");
  review.type = "button";
  review.textContent = "送審";
  const failed = document.createElement("button");
  failed.type = "button";
  failed.textContent = "標記失敗";
  const complete = document.createElement("button");
  complete.type = "button";
  complete.className = "primary";
  complete.textContent = "完成並封存";
  actions.append(close, run, waiting, blocked, review, failed, complete);
  body.append(actions);
  close.addEventListener("click", closeModal);
  run.addEventListener("click", () => setTaskStatus(task.id, "pending"));
  waiting.addEventListener("click", () => setTaskStatus(task.id, "waiting"));
  blocked.addEventListener("click", () => setTaskStatus(task.id, "blocked"));
  review.addEventListener("click", () => setTaskStatus(task.id, "review"));
  failed.addEventListener("click", () => setTaskStatus(task.id, "failed"));
  complete.addEventListener("click", async () => {
    const response = await command({
      kind: "task.complete",
      id: task.id,
      payload: { summary: task.summary || "由使用者標記完成" },
    });
    if (response.ok) {
      toast("任務已完成並封存", "ok");
      closeModal();
      await loadAll();
    } else {
      toast(response.error || "任務完成失敗", "err");
    }
  });
  showModal(`任務：${task.title || task.id}`, body);
}

async function setTaskStatus(taskId, status) {
  const response = await command({ kind: "task.status", id: taskId, payload: { status } });
  if (response.ok) {
    toast("已更新任務狀態", "ok");
    closeModal();
    await loadAll();
  } else {
    toast(response.error || "更新任務失敗", "err");
  }
}

function makeToolRow(tool, onToggled) {
  const row = document.createElement("article");
  const kind = tool.kind || "tool";
  const enabled = Boolean(tool.enabled);
  const available = Boolean(tool.available);
  row.className = `tool-row tool-kind-${kind} ${available ? "tool-available" : "tool-missing"}`;
  row.innerHTML = `<div><span class="tool-name"></span><span class="tool-meta"></span></div><button type="button"></button>`;
  row.querySelector(".tool-name").textContent = tool.name || "tool";
  if (tool.source === "builtin") {
    const badge = document.createElement("span");
    badge.className = "tool-badge tool-badge-builtin";
    badge.textContent = "內建";
    row.querySelector(".tool-name").after(badge);
  }
  row.querySelector(".tool-meta").textContent = `${kind} / ${available ? "available" : "missing"}`;
  const button = row.querySelector("button");
  button.textContent = enabled ? "On" : "Off";
  button.className = enabled ? "tool-toggle-on" : "tool-toggle-off";
  button.disabled = !["skill", "mcp"].includes(kind) || !available;
  button.addEventListener("click", async () => {
    await command({ kind: "tool.setEnabled", payload: { kind, name: tool.name, enabled: !enabled } });
    await loadAll();
    onToggled();
  });
  if (kind === "skill") {
    const remove = document.createElement("button");
    remove.type = "button";
    remove.className = "tool-toggle-off";
    remove.textContent = "刪除";
    remove.addEventListener("click", async () => {
      if (!window.confirm(`確定刪除技能「${tool.name}」？預設技能刪除後，升級也不會再加回來。`)) return;
      const response = await command({ kind: "skill.remove", payload: { name: tool.name }, confirm: true });
      if (response.ok) {
        toast("已刪除技能", "ok");
      } else {
        toast(response.error || "刪除技能失敗", "err");
      }
      await loadAll();
      onToggled();
    });
    row.append(remove);
  }
  return row;
}

// 把所有工具列渲染進容器。
function renderToolRows(container) {
  container.innerHTML = "";
  if (!state.tools.length) {
    const empty = document.createElement("p");
    empty.className = "modal-empty";
    empty.textContent = "目前沒有工具";
    container.append(empty);
    return;
  }
  state.tools.forEach((tool) => {
    container.append(makeToolRow(tool, () => renderToolRows(container)));
  });
}

const TOOL_TABS = [
  { id: "skill", label: "Skills", match: (t) => (t.kind || "") === "skill" },
  { id: "mcp", label: "MCP / 工具", match: (t) => (t.kind || "") === "mcp" },
  { id: "other", label: "其他", match: (t) => ["adapter", "cx"].includes(t.kind || "") },
];

// 全域工具管理彈窗：每列一顆 On/Off 按鈕（tool.setEnabled）。
function openToolsModal() {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const availableCount = state.tools.filter((tool) => tool.available).length;

  const tabs = document.createElement("div");
  tabs.className = "tool-tabs";
  const list = document.createElement("div");
  list.className = "modal-results tools-modal-list";

  let activeTab = "skill";

  const renderRowsInto = (items, container) => {
    items.forEach((tool) => {
      container.append(makeToolRow(tool, renderActive));
    });
  };

  const renderActive = () => {
    list.innerHTML = "";
    const items = state.tools.filter((tool) => {
      const tab = TOOL_TABS.find((t) => t.id === activeTab);
      return tab ? tab.match(tool) : false;
    });
    if (!items.length) {
      const empty = document.createElement("p");
      empty.className = "modal-empty";
      empty.textContent = "此分類目前沒有工具";
      list.append(empty);
      return;
    }
    if (activeTab === "mcp") {
      const imported = items.filter((t) => t.source !== "builtin");
      const builtin = items.filter((t) => t.source === "builtin");
      renderRowsInto(imported, list);
      if (builtin.length) {
        const heading = document.createElement("h4");
        heading.className = "tool-group-heading";
        heading.textContent = "內建工具";
        list.append(heading);
        renderRowsInto(builtin, list);
      }
    } else {
      renderRowsInto(items, list);
    }
  };

  const renderTabs = () => {
    tabs.innerHTML = "";
    TOOL_TABS.forEach((tab) => {
      const count = state.tools.filter(tab.match).length;
      const btn = document.createElement("button");
      btn.type = "button";
      btn.textContent = `${tab.label} (${count})`;
      btn.className = tab.id === activeTab ? "active" : "";
      btn.addEventListener("click", () => {
        activeTab = tab.id;
        renderTabs();
        renderActive();
      });
      tabs.append(btn);
    });
  };

  renderTabs();
  renderActive();
  body.append(tabs, list);
  showModal(`工具（${availableCount}/${state.tools.length}）`, body);
}

function copyToClipboardWithToast(text, message) {
  if (!text) return;
  if (navigator.clipboard?.writeText) {
    navigator.clipboard.writeText(text).then(
      () => toast(message || "已複製", "ok"),
      () => toast("複製失敗", "err")
    );
    return;
  }
  const ta = document.createElement("textarea");
  ta.value = text;
  ta.style.position = "fixed";
  ta.style.opacity = "0";
  document.body.append(ta);
  ta.select();
  try {
    document.execCommand("copy");
    toast(message || "已複製", "ok");
  } catch {
    toast("複製失敗", "err");
  } finally {
    ta.remove();
  }
}

function renderPills() {
  if (!agentPillsEl) return;
  agentPillsEl.innerHTML = "";
  agentPillsEl.hidden = true;
}

function renderUiRequests() {
  const pending = (state.uiRequests || []).filter((request) => request.status === "pending");
  document.querySelectorAll(".request-toast").forEach((node) => node.remove());
  pending.forEach((request) => {
    const item = document.createElement("div");
    item.className = "toast request-toast";
    const title = document.createElement("strong");
    title.textContent = request.title || "Agent request";
    const message = document.createElement("p");
    message.textContent = request.message || "";
    const actions = document.createElement("div");
    actions.className = "request-actions";
    (request.options || ["approve", "deny"]).forEach((option) => {
      const button = document.createElement("button");
      button.type = "button";
      button.textContent = option;
      button.addEventListener("click", async () => {
        const response = await command({ kind: "ui.resolve", id: request.id, payload: { response: option } });
        if (response.ok) {
          state.uiRequests = state.uiRequests.map((item) => (item.id === request.id ? response.request : item));
          renderUiRequests();
          toast(`已回覆：${option}`, "ok");
        } else {
          toast(response.error || "回覆 request 失敗", "err");
        }
      });
      actions.append(button);
    });
    item.append(title, message, actions);
    toastRoot.append(item);
  });
}

async function openSearchModal() {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const input = document.createElement("input");
  input.className = "modal-input";
  input.placeholder = "搜尋記憶庫...";
  const results = document.createElement("div");
  results.className = "modal-results";
  const button = document.createElement("button");
  button.type = "button";
  button.className = "primary";
  button.textContent = "搜尋";
  body.append(makeField("關鍵字", input), button, results);
  async function run() {
    const query = input.value.trim();
    if (!query) return;
    results.textContent = "搜尋中...";
    const response = await command({ kind: "memory.search", payload: { query, limit: 12 } });
    renderModalSearchResults(results, response.hits || response.memories || []);
  }
  button.addEventListener("click", run);
  input.addEventListener("keydown", (event) => {
    if (event.key === "Enter") {
      event.preventDefault();
      run();
    }
  });
  showModal("搜尋記憶庫", body);
  setTimeout(() => input.focus(), 30);
}

// 整合終端機：開一個 shell（後端 /ws/terminal）；opts.cwd 可指定起始目錄。
async function openTerminalModal(opts = {}) {
  const config = await apiFetch("/api/config").then((res) => res.json()).catch(() => null);
  if (!config?.config?.allowIntegratedTerminal) {
    toast("整合終端機已停用；請在 config.json 設定 allowIntegratedTerminal=true 後重啟", "err");
    return;
  }
  const cwdOverride = typeof opts.cwd === "string" && opts.cwd.length ? opts.cwd : null;
  const titleSuffix = opts.label ? `（${opts.label}）` : "";
  const body = document.createElement("div");
  body.className = "terminal-modal";
  const status = document.createElement("div");
  status.className = "terminal-status";
  status.textContent = "啟動終端機中...";
  const mount = document.createElement("div");
  mount.className = "terminal-mount";
  body.append(status, mount);
  showModal(`整合終端機${titleSuffix}`, body);

  const loaded = await window.CLItalkTerminal.load();
  const handle = window.CLItalkTerminal.create(mount, {
    theme: document.documentElement.dataset.theme === "dark" ? "dark" : "light",
  });
  const fitTerminal = () => {
    requestAnimationFrame(() => {
      requestAnimationFrame(() => handle.fit());
    });
  };
  fitTerminal();
  const resizeObserver = new ResizeObserver(fitTerminal);
  resizeObserver.observe(mount);
  window.addEventListener("resize", fitTerminal);
  if (!loaded) {
    handle.write("xterm.js 載入失敗，已退回簡易終端機。\n");
  }

  const wsProtocol = location.protocol === "https:" ? "wss:" : "ws:";
  const params = new URLSearchParams();
  if (apiToken) params.set("token", apiToken);
  const effectiveCwd = cwdOverride;
  if (effectiveCwd) params.set("cwd", effectiveCwd);
  const ws = new WebSocket(`${wsProtocol}//${location.host}/ws/terminal?${params.toString()}`);
  let active = true;

  ws.addEventListener("open", () => {
    if (!active) return;
    status.textContent = "終端機已連線";
    fitTerminal();
    handle.focus();
  });
  ws.addEventListener("message", (event) => {
    if (!active) return;
    let msg;
    try {
      msg = JSON.parse(event.data);
    } catch {
      return;
    }
    if (msg.type === "output") {
      handle.write(msg.data || "");
    } else if (msg.type === "ready") {
      status.textContent = `shell：${msg.shell}　起始目錄：${msg.cwd || "(伺服器目錄)"}`;
      fitTerminal();
      handle.focus();
    } else if (msg.type === "exit") {
      handle.write(`\r\n[終端機行程已結束，結束碼 ${msg.code == null ? "未知" : msg.code}]\r\n`);
      status.textContent = "終端機行程已結束";
    } else if (msg.type === "error") {
      status.textContent = msg.message || "終端機錯誤";
      handle.write(`\r\n${msg.message || "終端機錯誤"}\r\n`);
    }
  });
  ws.addEventListener("close", () => {
    if (active) status.textContent = "終端機連線已關閉";
  });
  ws.addEventListener("error", () => {
    if (active) status.textContent = "終端機連線發生錯誤";
  });

  handle.onInput((line) => {
    if (ws.readyState === WebSocket.OPEN) {
      ws.send(JSON.stringify({ type: "input", data: line }));
    }
  });

  state.modalCleanup = () => {
    active = false;
    try {
      ws.close();
    } catch (e) {
    }
    try {
      handle.dispose();
    } catch (e) {
    }
    resizeObserver.disconnect();
    window.removeEventListener("resize", fitTerminal);
  };
}

function renderModalSearchResults(container, hits) {
  container.innerHTML = "";
  const list = Array.isArray(hits) ? hits : [];
  if (!list.length) {
    container.textContent = "沒有符合的結果";
    return;
  }
  list.forEach((hit) => {
    const entry = hit.entry || hit;
    const row = document.createElement("article");
    row.className = "search-result";
    row.innerHTML = `<small></small><div></div>`;
    row.querySelector("small").textContent = `${entry.scope || "global"} / score ${hit.score || 0}`;
    row.querySelector("div").textContent = hit.snippet || entry.text || "";
    container.append(row);
  });
}

async function openStatsModal() {
  const [memoryStatus, config] = await Promise.all([
    command({ kind: "memory.status" }),
    apiFetch("/api/config").then((res) => res.json()).catch(() => null),
  ]);
  const body = document.createElement("div");
  body.className = "settings-stack";
  const grid = document.createElement("div");
  grid.className = "stat-grid";
  [
    ["Sessions", state.sessions.length],
    ["Tasks", state.tasks.length],
    ["Butlers", state.butlers.length],
    ["Tools", state.tools.length],
    ["Memory", memoryStatus.memory?.storeEntries || 0],
  ].forEach(([label, value]) => {
    const cell = document.createElement("div");
    cell.className = "stat-cell";
    cell.innerHTML = `<strong></strong><span></span>`;
    cell.querySelector("strong").textContent = value;
    cell.querySelector("span").textContent = label;
    grid.append(cell);
  });
  const raw = document.createElement("pre");
  raw.className = "modal-pre";
  raw.textContent = JSON.stringify({ memory: memoryStatus.memory, config: config?.config }, null, 2);
  body.append(grid, raw);
  showModal("統計檢視", body);
}

async function openSemanticModal() {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const commandSelect = document.createElement("select");
  commandSelect.className = "modal-input";
  ["overview", "symbols", "definition", "references", "lang-list", "cache-path"].forEach((name) => {
    const option = document.createElement("option");
    option.value = name;
    option.textContent = name;
    commandSelect.append(option);
  });
  const nameInput = document.createElement("input");
  nameInput.className = "modal-input";
  nameInput.placeholder = "symbol name，definition/references 使用";
  const pathInput = document.createElement("input");
  pathInput.className = "modal-input";
  pathInput.value = ".";
  const run = document.createElement("button");
  run.type = "button";
  run.className = "primary";
  run.textContent = "執行";
  const output = document.createElement("div");
  output.className = "semantic-results";
  body.append(
    makeField("CX 指令", commandSelect),
    makeField("名稱", nameInput),
    makeField("路徑/Root", pathInput),
    run,
    output,
  );
  run.addEventListener("click", async () => {
    output.textContent = "執行中...";
    const cxCommand = commandSelect.value;
    const payload = {
      command: cxCommand,
      root: pathInput.value,
      path: pathInput.value,
      name: nameInput.value,
      limit: 50,
    };
    const response = await command({ kind: "cx.run", payload });
    renderSemanticResult(output, response);
  });
  showModal("語意搜尋 / 定位", body);
}

function renderSemanticResult(container, response) {
  container.innerHTML = "";
  if (!response.ok && response.error) {
    const error = document.createElement("div");
    error.className = "semantic-error";
    error.textContent = response.error;
    container.append(error);
    return;
  }
  const cx = response.cx || {};
  const stdout = cx.stdout || "";
  const stderr = cx.stderr || "";
  let parsed = null;
  try {
    parsed = stdout.trim() ? JSON.parse(stdout) : null;
  } catch {
    parsed = null;
  }
  if (parsed) {
    const rows = Array.isArray(parsed) ? parsed : Object.entries(parsed).map(([key, value]) => ({ key, value }));
    rows.slice(0, 80).forEach((item) => {
      const row = document.createElement("article");
      row.className = "semantic-row";
      const key = item.name || item.symbol || item.path || item.key || "result";
      row.innerHTML = `<strong></strong><small></small>`;
      row.querySelector("strong").textContent = key;
      row.querySelector("small").textContent = typeof item.value === "string" ? item.value : JSON.stringify(item.value ?? item);
      container.append(row);
    });
  } else {
    const lines = stdout.split(/\r?\n/).filter(Boolean);
    lines.slice(0, 120).forEach((line) => {
      const row = document.createElement("article");
      row.className = "semantic-row";
      row.textContent = line;
      container.append(row);
    });
  }
  if (stderr.trim()) {
    const err = document.createElement("pre");
    err.className = "modal-pre semantic-stderr";
    err.textContent = stderr.trim();
    container.append(err);
  }
  if (!container.childNodes.length) container.textContent = "沒有結果";
}

function buildTelegramSettingsSection(status) {
  const section = document.createElement("section");
  section.className = "settings-section";
  const title = document.createElement("h3");
  title.textContent = t("settings.telegram");
  const configured = document.createElement("input");
  const running = document.createElement("input");
  [configured,running].forEach(input => {input.className="modal-input";input.readOnly=true;});
  const render = data => {
    configured.value = t(!data ? "settings.telegramUnknown" : data.configured ? "settings.telegramConfigured" : "settings.telegramNotConfigured");
    running.value = t(!data ? "settings.telegramUnknown" : data.running ? "settings.telegramRunning" : "settings.telegramStopped");
  };
  render(status);
  const hint = document.createElement("p");
  hint.className = "settings-hint";
  hint.textContent = t("settings.telegramHint");
  const refresh = document.createElement("button");
  refresh.type = "button";
  refresh.textContent = t("settings.telegramRefresh");
  refresh.addEventListener("click",async () => {
    refresh.disabled = true;
    try {
      const response = await command({kind:"query",resource:"telegramStatus"});
      if (!response.ok || typeof response.data?.configured !== "boolean" || typeof response.data?.running !== "boolean") {
        throw new Error(t("settings.telegramCheckFailed"));
      }
      render(response.data);
    } catch {
      toast(t("settings.telegramCheckFailed"),"err");
    } finally { refresh.disabled = false; }
  });
  section.append(title,makeField("Bot Token",configured),makeField(t("settings.telegramClient"),running),hint,refresh);
  return section;
}

async function openSettingsModal() {
  const [config, savedDiscord, telegramStatus] = await Promise.all([
    apiFetch("/api/config").then((res) => res.json()).catch(() => null),
    command({ kind: "discord.settings" }).then((res) => res.settings).catch(() => null),
    command({kind:"query",resource:"telegramStatus"}).then(res => res.ok ? res.data : null).catch(() => null),
  ]);
  const discordSettings = savedDiscord || state.discordSettings || {};
  const body = document.createElement("div");
  body.className = "settings-stack";
  body.dataset.modalSize = "settings";

  const llmSourcesSection = window.CLItalkLlmSources?.buildSection({
    command,
    toast,
    t,
    getProviderUsage: () => state.providerUsage,
    refreshProviderUsage: async () => {
      const response = await command({ kind: "query", resource: "providerUsageRefresh" });
      if (response.ok) {
        state.providerUsage = response.data;
        renderQuotaPill();
      }
      return response;
    },
  });

  const discord = document.createElement("section");
  discord.className = "settings-section";
  discord.innerHTML = `<h3></h3>`;
  discord.querySelector("h3").textContent = t("settings.discord");
  const token = document.createElement("input");
  token.type = "password";
  token.className = "modal-input";
  token.placeholder = discordSettings.tokenSet ? t("settings.discordTokenSet") : t("settings.discordTokenEmpty");
  const guild = document.createElement("input");
  guild.className = "modal-input";
  guild.placeholder = t("settings.discordGuild");
  guild.value = discordSettings.guildId || "";
  const channel = document.createElement("input");
  channel.className = "modal-input";
  channel.placeholder = t("settings.discordChannel");
  channel.value = discordSettings.channelId || "";
  const saveDiscord = document.createElement("button");
  saveDiscord.type = "button";
  saveDiscord.className = "primary";
  saveDiscord.textContent = t("settings.discordSave");
  saveDiscord.addEventListener("click", async () => {
    const tokenValue = token.value.trim();
    const response = await command({
      kind: "discord.save",
      payload: {
        guildId: guild.value,
        channelId: channel.value,
        tokenSet: tokenValue ? true : undefined,
      },
    });
    if (response.ok) {
      state.discordSettings = response.settings || {};
      token.value = "";
      token.placeholder = state.discordSettings.tokenSet ? t("settings.discordTokenSet") : t("settings.discordTokenEmpty");
      toast(t("settings.discordSaved"), "ok");
    } else {
      toast(response.error || t("settings.discordSaveFailed"), "err");
    }
  });
  discord.append(makeField("Discord Bot Token", token), makeField("Guild", guild), makeField("Channel", channel), saveDiscord);

  const tools = document.createElement("section");
  tools.className = "settings-section";
  tools.innerHTML = `<h3></h3>`;
  tools.querySelector("h3").textContent = t("settings.tools");
  [
    ["Skills", t("settings.toolSkillDesc"), () => openToolCreateModal("skill")],
    ["MCP", t("settings.toolMcpDesc"), () => openToolCreateModal("mcp")],
  ].forEach(([label, desc, handler]) => {
    const row = document.createElement("div");
    row.className = "settings-action-row";
    row.innerHTML = `<div><strong></strong><span></span></div><button type="button"></button>`;
    row.querySelector("strong").textContent = label;
    row.querySelector("span").textContent = desc;
    const button = row.querySelector("button");
    button.textContent = label === "MCP" ? t("settings.addMcp") : t("settings.addSkill");
    button.addEventListener("click", handler);
    tools.append(row);
  });

  const cfg = config?.config || {};
  const tabs = [
    {
      id: "llm",
      label: t("settings.tab.llm"),
      icon: SETTINGS_TAB_ICONS.llm,
      sections: [llmSourcesSection].filter(Boolean),
    },
    {
      id: "connections",
      label: t("settings.tab.connections"),
      icon: SETTINGS_TAB_ICONS.connections,
      sections: [discord, buildTelegramSettingsSection(telegramStatus), buildAuthTokenSection()],
    },
    {
      id: "tools",
      label: t("settings.tab.tools"),
      icon: SETTINGS_TAB_ICONS.tools,
      sections: [tools, buildAgentToolsSection()],
    },
    {
      id: "runtime",
      label: t("settings.tab.runtime"),
      icon: SETTINGS_TAB_ICONS.runtime,
      sections: [
        buildGeneralSettingsSection(cfg),
        buildQuotaSettingsSection(cfg),
        buildComposerSettingsSection(),
        buildClaudePermissionSection(),
      ],
    },
    {
      id: "advanced",
      label: t("settings.tab.advanced"),
      icon: SETTINGS_TAB_ICONS.advanced,
      sections: [
        buildBackendMaintenanceSection(),
        settingsSection(t("settings.runtime"), [
          [t("settings.webAddress"), location.origin],
          [t("settings.dataDir"), cfg.dataDir || ".clitalk-rust"],
          [t("settings.defaultProvider"), cfg.defaultProvider || "claude"],
          [t("settings.versionPath"), "Rust root"],
        ]),
        buildLanguageSettingsSection(),
        buildFeatureFlagsSection(cfg),
      ],
    },
  ];
  mountSettingsTabs(body, tabs);
  showModal(t("settings.title"), body);
  state.modalCleanup = () => {
    settingsBannerCtl = null;
    window.CLItalkLlmSources?.dispose(llmSourcesSection);
  };
}

const SETTINGS_LAST_TAB_KEY = "clitalk.settings.lastTab";
let settingsRestartRequired = false;
let settingsBannerCtl = null;

const SETTINGS_TAB_ICONS = {
  llm:
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><polygon points="12 2 2 7 12 12 22 7 12 2"/><polyline points="2 17 12 22 22 17"/><polyline points="2 12 12 17 22 12"/></svg>',
  connections:
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M9 17H7A5 5 0 0 1 7 7h2"/><path d="M15 7h2a5 5 0 0 1 0 10h-2"/><line x1="8" y1="12" x2="16" y2="12"/></svg>',
  tools:
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14.7 6.3a4 4 0 0 0-5.4 5.4L3 18v3h3l6.3-6.3a4 4 0 0 0 5.4-5.4l-2.5 2.5-2.5-2.5z"/></svg>',
  runtime:
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 0 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 0 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 0 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 0 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z"/></svg>',
  advanced:
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><line x1="4" y1="21" x2="4" y2="14"/><line x1="4" y1="10" x2="4" y2="3"/><line x1="12" y1="21" x2="12" y2="12"/><line x1="12" y1="8" x2="12" y2="3"/><line x1="20" y1="21" x2="20" y2="16"/><line x1="20" y1="12" x2="20" y2="3"/><line x1="1" y1="14" x2="7" y2="14"/><line x1="9" y1="8" x2="15" y2="8"/><line x1="17" y1="16" x2="23" y2="16"/></svg>',
};

// 把分頁殼層掛進 body：建立 banner、分頁列、面板，並還原上次的分頁。
function mountSettingsTabs(body, tabs) {
  const banner = buildSettingsBanner();
  body.append(banner.el);

  const tablist = document.createElement("div");
  tablist.className = "settings-tablist";
  tablist.setAttribute("role", "tablist");
  tablist.setAttribute("aria-label", t("settings.title"));

  const panels = document.createElement("div");
  panels.className = "settings-tabpanels";

  const buttons = new Map();
  const panelEls = new Map();

  tabs.forEach((tab) => {
    const button = document.createElement("button");
    button.type = "button";
    button.className = "settings-tab";
    button.dataset.tabId = tab.id;
    button.setAttribute("role", "tab");
    button.id = `settings-tab-${tab.id}`;
    button.setAttribute("aria-controls", `settings-panel-${tab.id}`);
    button.innerHTML = `<span class="settings-tab-ico">${tab.icon || ""}</span><span class="settings-tab-label"></span>`;
    button.querySelector(".settings-tab-label").textContent = tab.label;
    buttons.set(tab.id, button);
    tablist.append(button);

    const panel = document.createElement("div");
    panel.className = "settings-tabpanel settings-stack";
    panel.id = `settings-panel-${tab.id}`;
    panel.setAttribute("role", "tabpanel");
    panel.setAttribute("aria-labelledby", `settings-tab-${tab.id}`);
    panel.hidden = true;
    tab.sections.forEach((section) => section && panel.append(section));
    panels.append(panel);
    panelEls.set(tab.id, panel);
  });

  const activate = (tabId) => {
    const tab = tabs.find((item) => item.id === tabId) || tabs[0];
    buttons.forEach((button, id) => {
      const on = id === tab.id;
      button.classList.toggle("active", on);
      button.setAttribute("aria-selected", on ? "true" : "false");
      button.tabIndex = on ? 0 : -1;
    });
    panelEls.forEach((panel, id) => {
      panel.hidden = id !== tab.id;
    });
    try {
      localStorage.setItem(SETTINGS_LAST_TAB_KEY, tab.id);
    } catch {
    }
  };

  tablist.addEventListener("keydown", (event) => {
    if (event.key !== "ArrowRight" && event.key !== "ArrowLeft") return;
    const ids = tabs.map((tab) => tab.id);
    const current = ids.findIndex((id) => buttons.get(id)?.classList.contains("active"));
    const delta = event.key === "ArrowRight" ? 1 : -1;
    const next = ids[(current + delta + ids.length) % ids.length];
    activate(next);
    buttons.get(next)?.focus();
    event.preventDefault();
  });

  buttons.forEach((button, id) => button.addEventListener("click", () => activate(id)));

  body.append(tablist, panels);

  let initial = tabs[0]?.id;
  try {
    const saved = localStorage.getItem(SETTINGS_LAST_TAB_KEY);
    if (saved && buttons.has(saved)) initial = saved;
  } catch {
  }
  activate(initial);

  settingsBannerCtl = banner;
  banner.refresh();
}

// 建立 dirty / restart-required 狀態橫幅，回傳控制器。
function buildSettingsBanner() {
  let dirty = false;
  const el = document.createElement("div");
  el.className = "settings-banner";
  el.setAttribute("role", "status");
  el.setAttribute("aria-live", "polite");
  el.hidden = true;

  const icon = document.createElement("span");
  icon.className = "settings-banner-ico";
  const text = document.createElement("span");
  text.className = "settings-banner-text";
  const restartBtn = document.createElement("button");
  restartBtn.type = "button";
  restartBtn.className = "settings-banner-restart";
  restartBtn.textContent = t("settings.banner.restartNow");
  restartBtn.hidden = true;
  restartBtn.addEventListener("click", async () => {
    const ok = window.confirm(t("settings.backendRebuildHint"));
    if (!ok) return;
    await scheduleBackendRebuildRestart({
      button: restartBtn,
      reason: "restart from settings banner",
    });
    settingsRestartRequired = false;
    refresh();
  });

  const warnIcon =
    '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M10.29 3.86 1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0z"/><line x1="12" y1="9" x2="12" y2="13"/><line x1="12" y1="17" x2="12.01" y2="17"/></svg>';

  el.append(icon, text, restartBtn);

  const refresh = () => {
    if (settingsRestartRequired) {
      el.hidden = false;
      el.dataset.tone = "restart";
      icon.innerHTML = warnIcon;
      text.textContent = t("settings.banner.restartRequired");
      restartBtn.hidden = false;
    } else if (dirty) {
      el.hidden = false;
      el.dataset.tone = "dirty";
      icon.innerHTML = warnIcon;
      text.textContent = t("settings.banner.unsaved");
      restartBtn.hidden = true;
    } else {
      el.hidden = true;
    }
  };

  return {
    el,
    refresh,
    markDirty() {
      dirty = true;
      refresh();
    },
    clearDirty() {
      dirty = false;
      refresh();
    },
    markRestartRequired() {
      settingsRestartRequired = true;
      refresh();
    },
  };
}

// 供存檔 handler 共用：標記未儲存變更。
function settingsMarkDirty() {
  settingsBannerCtl?.markDirty();
}
function settingsClearDirty() {
  settingsBannerCtl?.clearDirty();
}
// 依 config.set 回應的 restartRequired 於 banner 標記需要重啟。
function settingsNoteResponseRestart(response) {
  if (response && response.restartRequired) settingsBannerCtl?.markRestartRequired();
}

// Connections 分頁的 auth-token 區塊：唯讀顯示遮罩後的 token 並可複製。
function buildAuthTokenSection() {
  const section = document.createElement("section");
  section.className = "settings-section";
  section.innerHTML = `<h3></h3>`;
  section.querySelector("h3").textContent = t("settings.authToken");

  const hint = document.createElement("p");
  hint.className = "settings-hint";
  hint.textContent = t("settings.authTokenHint");
  section.append(hint);

  const row = document.createElement("div");
  row.className = "settings-action-row";
  const info = document.createElement("div");
  const strong = document.createElement("strong");
  strong.textContent = t("settings.authTokenLabel");
  const span = document.createElement("span");
  span.className = "settings-token-mask";
  span.textContent = maskToken(apiToken);
  info.append(strong, span);
  const copy = document.createElement("button");
  copy.type = "button";
  copy.textContent = t("settings.authTokenCopy");
  copy.disabled = !apiToken;
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(apiToken);
      toast(t("settings.authTokenCopied"), "ok");
    } catch {
      toast(t("settings.authTokenCopyFailed"), "err");
    }
  });
  row.append(info, copy);
  section.append(row);
  return section;
}

// token 遮罩：保留前後各 4 碼，中間以 … 代替；空值給佔位字串。
function maskToken(token) {
  if (!token) return t("settings.authTokenEmpty");
  if (token.length <= 8) return "••••";
  return `${token.slice(0, 4)}…${token.slice(-4)}`;
}

// Advanced 分頁的 feature flags 區塊（唯讀顯示後端旗標）。
function buildFeatureFlagsSection(config) {
  const flags = [
    ["streamJsonEnabled", config.streamJsonEnabled],
    ["allowIntegratedTerminal", config.allowIntegratedTerminal],
    ["allowAdapterExecution", config.allowAdapterExecution],
  ];
  return settingsSection(
    t("settings.featureFlags"),
    flags.map(([key, value]) => [key, value === undefined ? "—" : value ? "on" : "off"]),
  );
}

function buildQuotaSettingsSection(config) {
  const section = document.createElement("section");
  section.className = "settings-section";
  section.innerHTML = `<h3></h3>`;
  section.querySelector("h3").textContent = t("settings.quota");

  const usageBox = document.createElement("div");
  usageBox.className = "quota-settings-grid";
  renderQuotaSettingsGrid(usageBox);

  const refreshSeconds = document.createElement("input");
  refreshSeconds.type = "number";
  refreshSeconds.className = "modal-input";
  refreshSeconds.min = "60";
  refreshSeconds.max = "3600";
  refreshSeconds.value = String(config.providerUsageRefreshSeconds ?? state.providerUsage?.refreshSeconds ?? 300);

  refreshSeconds.addEventListener("change", settingsMarkDirty);

  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const refresh = document.createElement("button");
  refresh.type = "button";
  refresh.textContent = t("settings.quotaRefreshNow");
  const save = document.createElement("button");
  save.type = "button";
  save.className = "primary";
  save.textContent = t("settings.quotaSave");
  actions.append(refresh, save);

  refresh.addEventListener("click", async () => {
    refresh.disabled = true;
    const response = await command({ kind: "query", resource: "providerUsageRefresh" });
    refresh.disabled = false;
    if (response.ok) {
      state.providerUsage = response.data;
      renderQuotaPill();
      renderQuotaSettingsGrid(usageBox);
    } else {
      toast(response.error || "額度刷新失敗", "err");
    }
  });

  save.addEventListener("click", async () => {
    const refreshValue = window.CLItalkUtils.clamp(Number(refreshSeconds.value) || 300, 60, 3600);
    refreshSeconds.value = String(refreshValue);
    save.disabled = true;
    const response = await command({
      kind: "config.set",
      payload: {
        updates: {
          providerUsageRefreshSeconds: refreshValue,
        },
      },
      confirm: true,
    });
    save.disabled = false;
    if (response.ok) {
      settingsClearDirty();
      settingsNoteResponseRestart(response);
      toast(t("settings.quotaSaved"), "ok");
    } else {
      toast(response.error || t("settings.quotaSaveFailed"), "err");
    }
  });

  section.append(usageBox, makeField(t("settings.quotaRefresh"), refreshSeconds), actions);
  return section;
}

function renderQuotaSettingsGrid(container) {
  container.innerHTML = "";
  const providers = state.providerUsage?.providers || [];
  if (!providers.length) {
    const empty = document.createElement("p");
    empty.className = "settings-hint";
    empty.textContent = t("quota.unknown");
    container.append(empty);
    return;
  }
  providers.forEach((provider) => {
    const card = document.createElement("div");
    card.className = `quota-provider-card ${quotaTone(provider)}`;
    const windows = quotaWindowsOf(provider)
      .map((entry) => formatUsageWindow(entry.label, entry.window, provider.provider)?.text)
      .filter(Boolean);
    card.innerHTML = `
      <strong></strong>
      <span class="quota-provider-status"></span>
      <span class="quota-provider-windows"></span>
      <small></small>
    `;
    card.querySelector("strong").textContent = providerLabel(provider.provider);
    card.querySelector(".quota-provider-status").textContent = quotaStatusLabel(provider.status);
    card.querySelector(".quota-provider-windows").textContent = windows.length ? windows.join(" · ") : "--";
    const staleLines = quotaStaleLines(provider);
    card.querySelector("small").textContent = staleLines.length
      ? staleLines.join(" ／ ")
      : provider.note || provider.version || provider.source || "";
    container.append(card);
  });
}

function buildLanguageSettingsSection() {
  const section = document.createElement("section");
  section.className = "settings-section";
  const title = document.createElement("h3");
  title.textContent = t("settings.language");
  const language = document.createElement("select");
  language.className = "modal-input";
  SUPPORTED_LOCALES.forEach((item) => {
    const option = document.createElement("option");
    option.value = item.value;
    option.textContent = item.label;
    option.selected = currentLocale() === item.value;
    language.append(option);
  });
  language.addEventListener("change", () => {
    setLocale(language.value);
    applyI18n();
    renderAll();
    toast(t("settings.languageSaved"), "ok");
    openSettingsModal();
  });
  const hint = document.createElement("p");
  hint.className = "settings-hint";
  hint.textContent = t("settings.languageHint");
  section.append(title, makeField(t("settings.languageField"), language), hint);
  return section;
}

function buildComposerSettingsSection() {
  const section = document.createElement("section");
  section.className = "settings-section";
  section.innerHTML = `<h3></h3>`;
  section.querySelector("h3").textContent = t("settings.composer");

  const sendMode = document.createElement("select");
  sendMode.className = "modal-input";
  [
    ["enter", t("composer.shortcut.enter")],
    ["ctrlEnter", t("composer.shortcut.ctrlEnter")],
  ].forEach(([value, label]) => {
    const option = document.createElement("option");
    option.value = value;
    option.textContent = label;
    option.selected = composerSendMode() === value;
    sendMode.append(option);
  });
  sendMode.addEventListener("change", () => {
    setComposerSendMode(sendMode.value);
    updateComposerBusy();
    toast(t("settings.composerSaved"), "ok");
  });

  const hint = document.createElement("p");
  hint.className = "settings-hint";
  hint.textContent = t("settings.localHint");
  section.append(makeField(t("settings.composerShortcut"), sendMode), hint);
  return section;
}

function buildBackendMaintenanceSection() {
  const section = document.createElement("section");
  section.className = "settings-section";
  section.innerHTML = `<h3></h3>`;
  section.querySelector("h3").textContent = t("settings.backend");

  const row = document.createElement("div");
  row.className = "settings-action-row";
  row.innerHTML = `<div><strong></strong><span></span></div><button type="button"></button>`;
  row.querySelector("strong").textContent = t("settings.backendRebuild");
  row.querySelector("span").textContent = t("settings.backendRebuildHint");
  const button = row.querySelector("button");
  button.textContent = t("settings.backendRebuild");
  button.addEventListener("click", async () => {
    const ok = window.confirm(t("settings.backendRebuildHint"));
    if (!ok) return;
    await scheduleBackendRebuildRestart({
      button,
      reason: "manual backend restart from settings",
    });
  });
  section.append(row);
  return section;
}

// 「一般設定」區段：編輯白名單 config 欄位並持久化到 config.json（重啟後生效）。
function buildGeneralSettingsSection(config) {
  const section = document.createElement("section");
  section.className = "settings-section";
  section.innerHTML = `<h3></h3>`;
  section.querySelector("h3").textContent = t("settings.general");

  const hint = document.createElement("p");
  hint.className = "settings-hint";
  hint.textContent = t("settings.restartHint");
  section.append(hint);

  const integratedTerminal = document.createElement("input");
  integratedTerminal.type = "checkbox";
  integratedTerminal.checked = Boolean(config.allowIntegratedTerminal);

  const adapterExecution = document.createElement("input");
  adapterExecution.type = "checkbox";
  adapterExecution.checked = Boolean(config.allowAdapterExecution);

  const turnTimeout = document.createElement("input");
  turnTimeout.type = "number";
  turnTimeout.className = "modal-input";
  turnTimeout.min = "30";
  turnTimeout.max = "7200";
  turnTimeout.value = String(config.providerTurnTimeoutSeconds ?? 900);

  section.append(
    makeField(t("settings.integratedTerminal"), integratedTerminal),
    makeField(t("settings.adapterExecution"), adapterExecution),
    makeField(t("settings.turnTimeout"), turnTimeout),
  );

  [integratedTerminal, adapterExecution, turnTimeout].forEach((input) =>
    input.addEventListener("change", settingsMarkDirty),
  );

  const save = document.createElement("button");
  save.type = "button";
  save.className = "primary";
  save.textContent = t("settings.generalSave");
  save.addEventListener("click", async () => {
    const turnValue = window.CLItalkUtils.clamp(Number(turnTimeout.value) || 900, 30, 7200);
    turnTimeout.value = String(turnValue);
    save.disabled = true;
    const response = await command({
      kind: "config.set",
      payload: {
        updates: {
          allowIntegratedTerminal: integratedTerminal.checked,
          allowAdapterExecution: adapterExecution.checked,
          providerTurnTimeoutSeconds: turnValue,
        },
      },
      confirm: true,
    });
    save.disabled = false;
    if (response.ok) {
      const next = response.config || {};
      integratedTerminal.checked = Boolean(next.allowIntegratedTerminal);
      adapterExecution.checked = Boolean(next.allowAdapterExecution);
      if (next.providerTurnTimeoutSeconds != null) {
        turnTimeout.value = String(next.providerTurnTimeoutSeconds);
      }
      settingsClearDirty();
      settingsNoteResponseRestart(response);
      toast(t("settings.generalSaved"), "ok");
    } else {
      toast(response.error || t("settings.generalSaveFailed"), "err");
    }
  });
  section.append(save);
  return section;
}

const CLAUDE_PERMISSION_CATEGORIES = [
  { id: "read", label: "讀取檔案", note: "安全", rules: ["Read"] },
  { id: "edit", label: "編輯檔案", note: "會改檔", rules: ["Edit"] },
  { id: "write", label: "寫入/建立檔案", note: "會建檔/覆寫", rules: ["Write"] },
  {
    id: "bashRead",
    label: "執行指令（讀取類）",
    note: "只讀、安全",
    rules: [
      "Bash(ls *)",
      "Bash(cat *)",
      "Bash(grep *)",
      "Bash(git status *)",
      "Bash(git diff *)",
      "Bash(git log *)",
    ],
  },
  {
    id: "bashAll",
    label: "執行指令（全部）",
    note: "任何指令一律不再詢問",
    rules: ["Bash"],
    danger: true,
  },
  { id: "webFetch", label: "網路抓取", note: "", rules: ["WebFetch"] },
  { id: "webSearch", label: "網路搜尋", note: "", rules: ["WebSearch"] },
  { id: "mcpClitalk", label: "CliTalkAgent 工具", note: "CliTalkAgent 自家 MCP", rules: ["mcp__clitalk"] },
];

// 靜態類別加上每個已登錄 MCP 各一個類別（已被靜態類別涵蓋的規則不重複產生）。
function claudePermissionCategories(mcps) {
  const covered = new Set();
  CLAUDE_PERMISSION_CATEGORIES.forEach((category) => {
    category.rules.forEach((rule) => covered.add(rule));
  });
  const generated = [];
  (Array.isArray(mcps) ? mcps : []).forEach((mcp) => {
    const name = String(mcp?.name || "").trim();
    const rule = `mcp__${name}`;
    if (!name || covered.has(rule)) return;
    covered.add(rule);
    generated.push({ id: `mcp:${name}`, label: name, note: "MCP", rules: [rule] });
  });
  return CLAUDE_PERMISSION_CATEGORIES.concat(generated);
}

// 某類別的所有規則都在 allow 清單裡時為 ON。
function claudeCategoryEnabled(category, allowSet) {
  return category.rules.every((rule) => allowSet.has(rule));
}

// 新 allow ＝ 現有規則中不屬於任何類別者（原樣保留）加上勾選類別的規則，去重。
function claudeAllowUnion(categories, toggles, currentAllow) {
  const known = new Set();
  categories.forEach((category) => {
    category.rules.forEach((rule) => known.add(rule));
  });
  const set = new Set();
  (Array.isArray(currentAllow) ? currentAllow : []).forEach((rule) => {
    if (!known.has(rule)) set.add(rule);
  });
  categories.forEach((category) => {
    if (toggles[category.id]?.checked) {
      category.rules.forEach((rule) => set.add(rule));
    }
  });
  return Array.from(set);
}

async function openClaudePermissionModal() {
  const [res, mcpsRes] = await Promise.all([
    command({ kind: "permission.claude.get" }),
    command({ kind: "query", resource: "mcps" }).catch(() => null),
  ]);
  const allow = Array.isArray(res?.allow) ? res.allow : [];
  const defaults = Array.isArray(res?.default) ? res.default : [];
  const categories = claudePermissionCategories(mcpsRes?.data);
  let currentAllow = allow.slice();

  const body = document.createElement("div");
  body.className = "settings-stack";

  const hint = document.createElement("p");
  hint.className = "settings-hint";
  hint.textContent =
    "開啟＝claude 對該類操作不再詢問。變更於下次管家 session 啟動時生效。";
  body.append(hint);

  const list = document.createElement("div");
  list.className = "claude-perm-list";
  body.append(list);

  const toggles = {};
  const allowSet = new Set(allow);
  categories.forEach((category) => {
    const row = document.createElement("label");
    row.className = "claude-perm-row" + (category.danger ? " danger" : "");

    const info = document.createElement("span");
    info.className = "claude-perm-info";
    const name = document.createElement("strong");
    name.textContent = category.label;
    info.append(name);
    if (category.danger) {
      const warn = document.createElement("span");
      warn.className = "claude-perm-warn";
      warn.textContent = "⚠ 危險：" + (category.note || "");
      info.append(warn);
    } else if (category.note) {
      const note = document.createElement("span");
      note.className = "claude-perm-note";
      note.textContent = category.note;
      info.append(note);
    }

    const checkbox = document.createElement("input");
    checkbox.type = "checkbox";
    checkbox.checked = claudeCategoryEnabled(category, allowSet);
    toggles[category.id] = checkbox;

    row.append(checkbox, info);
    list.append(row);
  });

  const saveCurrent = async () => {
    const payloadAllow = claudeAllowUnion(categories, toggles, currentAllow);
    const response = await command({
      kind: "permission.claude.set",
      payload: { allow: payloadAllow },
    });
    if (response?.ok) {
      toast("已更新，下次管家啟動生效", "ok");
      currentAllow = Array.isArray(response.allow) ? response.allow : payloadAllow;
      const nextSet = new Set(currentAllow);
      categories.forEach((category) => {
        toggles[category.id].checked = claudeCategoryEnabled(category, nextSet);
      });
    } else {
      toast(response?.error || "更新失敗", "err");
    }
  };

  Object.values(toggles).forEach((checkbox) => {
    checkbox.addEventListener("change", saveCurrent);
  });

  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const reset = document.createElement("button");
  reset.type = "button";
  reset.textContent = "重設為預設";
  reset.addEventListener("click", async () => {
    const defaultSet = new Set(defaults);
    categories.forEach((category) => {
      toggles[category.id].checked = claudeCategoryEnabled(category, defaultSet);
    });
    await saveCurrent();
  });
  const back = document.createElement("button");
  back.type = "button";
  back.className = "primary";
  back.textContent = "確認";
  back.addEventListener("click", () => openSettingsModal());
  actions.append(reset, back);
  body.append(actions);

  showModal("claude 權限設定", body);
}

function buildClaudePermissionSection() {
  const section = document.createElement("section");
  section.className = "settings-section";
  section.innerHTML = `<h3></h3>`;
  section.querySelector("h3").textContent = "claude 權限";

  const row = document.createElement("div");
  row.className = "settings-action-row";
  row.innerHTML = `<div><strong></strong><span></span></div><button type="button"></button>`;
  row.querySelector("strong").textContent = "claude 權限設定";
  row.querySelector("span").textContent =
    "用開關設定 claude 對哪些操作不再詢問；下次管家啟動生效。";
  const button = row.querySelector("button");
  button.textContent = "開啟面板";
  button.addEventListener("click", openClaudePermissionModal);
  section.append(row);
  return section;
}

function openToolCreateModal(kind) {
  const body = document.createElement("div");
  body.className = "settings-stack";
  const name = document.createElement("input");
  name.className = "modal-input";
  name.placeholder = kind === "mcp" ? "例如 clitalk-tools" : "例如 semantic-memory";
  const desc = document.createElement("input");
  desc.className = "modal-input";
  desc.placeholder = "描述";
  const content = document.createElement("textarea");
  content.className = "persona-editor";
  const commandInput = document.createElement("input");
  commandInput.className = "modal-input";
  commandInput.placeholder = "command，例如 node";
  const argsInput = document.createElement("input");
  argsInput.className = "modal-input";
  argsInput.placeholder = "args，以空白分隔";
  const transportSelect = document.createElement("select");
  transportSelect.className = "modal-input";
  [
    ["stdio", "stdio（本機程序，spawn command）"],
    ["http", "HTTP（連常駐 server URL，更新免重啟）"],
  ].forEach(([value, label]) => {
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = label;
    transportSelect.append(opt);
  });
  const urlInput = document.createElement("input");
  urlInput.className = "modal-input";
  urlInput.placeholder = "url，例如 http://localhost:8848/mcp";
  const sourcePathInput = document.createElement("input");
  sourcePathInput.className = "modal-input";
  sourcePathInput.placeholder = "來源 .md 路徑（選填，設了改檔免重貼）";
  body.append(makeField("名稱", name));
  if (kind === "mcp") {
    const transportField = makeField("傳輸", transportSelect);
    const commandField = makeField("Command", commandInput);
    const argsField = makeField("Args", argsInput);
    const urlField = makeField("URL", urlInput);
    body.append(transportField, commandField, argsField, urlField);
    const syncTransport = () => {
      const http = transportSelect.value === "http";
      commandField.style.display = http ? "none" : "";
      argsField.style.display = http ? "none" : "";
      urlField.style.display = http ? "" : "none";
    };
    transportSelect.addEventListener("change", syncTransport);
    syncTransport();
  } else {
    body.append(
      makeField("描述", desc),
      makeField("來源檔路徑", sourcePathInput),
      makeField("Prompt 內容", content),
    );
  }
  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = "取消";
  const save = document.createElement("button");
  save.type = "button";
  save.className = "primary";
  save.textContent = "儲存";
  actions.append(cancel, save);
  body.append(actions);
  cancel.addEventListener("click", closeModal);
  save.addEventListener("click", async () => {
    const payload =
      kind === "mcp"
        ? transportSelect.value === "http"
          ? { name: name.value, transport: "http", url: urlInput.value }
          : {
              name: name.value,
              transport: "stdio",
              command: commandInput.value,
              args: argsInput.value.split(/\s+/).filter(Boolean),
            }
        : {
            name: name.value,
            description: desc.value,
            kind: "prompt",
            content: content.value,
            sourcePath: sourcePathInput.value,
          };
    const response = await command({ kind: kind === "mcp" ? "mcp.upsert" : "skill.upsert", payload });
    if (response.ok) {
      toast(`已新增 ${kind === "mcp" ? "MCP" : "Skill"}`, "ok");
      closeModal();
      await loadAll();
    } else {
      toast(response.error || "新增工具失敗", "err");
    }
  });
  showModal(kind === "mcp" ? "新增 MCP" : "新增 Skill", body);
  setTimeout(() => name.focus(), 30);
}

// 派工工具管理面板；命令走 agentTool.upsert / setEnabled / remove。
function buildAgentToolsSection() {
  const section = document.createElement("section");
  section.className = "settings-section";
  const heading = document.createElement("h3");
  heading.textContent = "派工工具";
  section.append(heading);

  const intro = document.createElement("p");
  intro.className = "settings-section-desc";
  intro.textContent = "管理主 agent 的工具登錄表（花園規劃、一般助理…）與其行為旗標。";
  section.append(intro);

  const list = document.createElement("div");
  list.className = "agent-tools-list";
  section.append(list);

  const addRow = document.createElement("div");
  addRow.className = "settings-action-row";
  addRow.innerHTML = `<div><strong></strong><span></span></div><button type="button"></button>`;
  addRow.querySelector("strong").textContent = "新增工具";
  addRow.querySelector("span").textContent = "登錄一個新的派工工具或直連工具。";
  const addBtn = addRow.querySelector("button");
  addBtn.textContent = "新增工具";
  addBtn.addEventListener("click", () => openAgentToolModal(null, () => renderAgentToolsList(list)));
  section.append(addRow);

  renderAgentToolsList(list);
  return section;
}

function renderAgentToolsList(list) {
  list.innerHTML = "";
  const tools = Array.isArray(state.agentTools) ? state.agentTools : [];
  if (!tools.length) {
    const empty = document.createElement("div");
    empty.className = "agent-tools-empty";
    empty.textContent = "尚無派工工具。";
    list.append(empty);
    return;
  }
  tools.forEach((tool) => list.append(buildAgentToolRow(tool, list)));
}

function buildAgentToolRow(tool, list) {
  const row = document.createElement("div");
  row.className = "agent-tool-row";

  const info = document.createElement("div");
  info.className = "agent-tool-info";

  const titleLine = document.createElement("div");
  titleLine.className = "agent-tool-title";
  const name = document.createElement("strong");
  name.textContent = tool.displayZh || tool.id || "(未命名)";
  const idTag = document.createElement("span");
  idTag.className = "agent-tool-id";
  idTag.textContent = tool.id || "";
  titleLine.append(name, idTag);
  info.append(titleLine);

  const badges = document.createElement("div");
  badges.className = "agent-tool-badges";
  if (tool.direct) badges.append(makeAgentToolBadge("🔵 直連", "direct"));
  if (tool.general) badges.append(makeAgentToolBadge("🟣 一般助理", "general"));
  badges.append(makeAgentToolBadge(`模型:${tool.model || window.CLItalkModels.subagentModel()}`, "model"));
  if (tool.skill) badges.append(makeAgentToolBadge(`skill:${tool.skill}`, "skill"));
  if (tool.mcpTool) badges.append(makeAgentToolBadge(tool.mcpTool, "mcp"));
  info.append(badges);
  row.append(info);

  const actions = document.createElement("div");
  actions.className = "agent-tool-actions";

  const toggle = document.createElement("label");
  toggle.className = "agent-tool-toggle";
  const toggleInput = document.createElement("input");
  toggleInput.type = "checkbox";
  toggleInput.checked = tool.enabled !== false;
  toggleInput.addEventListener("change", async () => {
    toggleInput.disabled = true;
    const response = await command({
      kind: "agentTool.setEnabled",
      payload: { id: tool.id, enabled: toggleInput.checked },
    });
    toggleInput.disabled = false;
    if (response.ok) {
      applyAgentToolsResponse(response);
      toast(toggleInput.checked ? "已啟用工具" : "已停用工具", "ok");
      renderAgentToolsList(list);
    } else {
      toggleInput.checked = !toggleInput.checked;
      toast(response.error || "切換啟用狀態失敗", "err");
    }
  });
  const toggleText = document.createElement("span");
  toggleText.textContent = "啟用";
  toggle.append(toggleInput, toggleText);
  actions.append(toggle);

  const edit = document.createElement("button");
  edit.type = "button";
  edit.textContent = "編輯";
  edit.addEventListener("click", () => openAgentToolModal(tool, () => renderAgentToolsList(list)));
  actions.append(edit);

  const remove = document.createElement("button");
  remove.type = "button";
  remove.className = "danger";
  remove.textContent = "刪除";
  remove.addEventListener("click", async () => {
    if (!window.confirm(`確定刪除工具「${tool.displayZh || tool.id}」？`)) return;
    const response = await command({ kind: "agentTool.remove", payload: { id: tool.id } });
    if (response.ok) {
      applyAgentToolsResponse(response);
      toast("已刪除工具", "ok");
      renderAgentToolsList(list);
    } else {
      toast(response.error || "刪除工具失敗", "err");
    }
  });
  actions.append(remove);

  row.append(actions);
  return row;
}

function makeAgentToolBadge(text, kind) {
  const badge = document.createElement("span");
  badge.className = `agent-tool-badge agent-tool-badge-${kind}`;
  badge.textContent = text;
  return badge;
}

// 命令回傳含最新 agentTools 清單時更新 state。
function applyAgentToolsResponse(response) {
  if (response && Array.isArray(response.agentTools)) {
    state.agentTools = response.agentTools;
  }
}

// 蒐集可供 typeahead 選取的 MCP 工具候選清單（來自 mcpTools、agentTools、skills），回傳去重後的候選陣列。
async function fetchAgentToolCandidates() {
  const [mcpToolsRes, agentToolsRes, skillsRes] = await Promise.all([
    command({ kind: "query", resource: "mcpTools" }).then((res) => res.data || []).catch(() => []),
    command({ kind: "query", resource: "agentTools" }).then((res) => res.data || []).catch(() => []),
    command({ kind: "query", resource: "skills" }).then((res) => res.data || []).catch(() => []),
  ]);
  const skillNames = new Set(
    (Array.isArray(skillsRes) ? skillsRes : [])
      .map((skill) => (typeof skill === "string" ? skill : skill?.name))
      .filter(Boolean),
  );
  const fullNames = new Set();
  (Array.isArray(mcpToolsRes) ? mcpToolsRes : []).forEach((tool) => {
    const name = typeof tool === "string" ? tool : tool?.name;
    if (!name) return;
    fullNames.add(name.includes("__") ? name : `mcp__clitalk__${name}`);
  });
  (Array.isArray(agentToolsRes) ? agentToolsRes : []).forEach((tool) => {
    if (tool && typeof tool.mcpTool === "string" && tool.mcpTool.trim()) {
      fullNames.add(tool.mcpTool.trim());
    }
  });
  return Array.from(fullNames)
    .sort((a, b) => a.localeCompare(b))
    .map((fullName) => deriveAgentToolFields(fullName, skillNames));
}

// 由 mcp__<server>__<tool> 全名推斷預填欄位。
function deriveAgentToolFields(fullName, skillNames) {
  let server = "";
  let toolPart = fullName;
  const match = /^mcp__([^_]+(?:[^_]|_(?!_))*?)__(.+)$/.exec(fullName);
  if (match) {
    server = match[1];
    toolPart = match[2];
  } else if (fullName.startsWith("mcp__")) {
    const parts = fullName.split("__").filter(Boolean);
    if (parts.length >= 3) {
      server = parts[1];
      toolPart = parts.slice(2).join("__");
    }
  }
  const skill = server && skillNames.has(server) ? server : server || "";
  const idSeed = toolPart || server || fullName;
  const id = idSeed.replace(/[^a-zA-Z0-9]+/g, "_").replace(/^_+|_+$/g, "").toLowerCase();
  return { fullName, server, toolPart, skill, id, displayZh: toolPart || server || fullName };
}

// 輕量 typeahead：列出候選、依輸入子字串篩選，可點選或用上下鍵+Enter 選取；選定時呼叫 onPick(candidate)。
function attachAgentToolTypeahead(input, candidates, onPick) {
  const menu = document.createElement("div");
  menu.className = "agent-tool-typeahead";
  menu.hidden = true;
  const wrap = document.createElement("div");
  wrap.className = "agent-tool-typeahead-wrap";
  input.parentNode.insertBefore(wrap, input);
  wrap.append(input, menu);

  let activeIndex = -1;
  let current = [];

  const close = () => {
    menu.hidden = true;
    activeIndex = -1;
  };
  const filterList = () => {
    const q = input.value.trim().toLowerCase();
    current = q
      ? candidates.filter((c) => c.fullName.toLowerCase().includes(q))
      : candidates.slice();
    render();
  };
  const render = () => {
    menu.innerHTML = "";
    if (!current.length) {
      close();
      return;
    }
    current.forEach((candidate, index) => {
      const item = document.createElement("div");
      item.className = "agent-tool-typeahead-item" + (index === activeIndex ? " active" : "");
      const main = document.createElement("strong");
      main.textContent = candidate.fullName;
      item.append(main);
      if (candidate.skill) {
        const sub = document.createElement("span");
        sub.textContent = `skill: ${candidate.skill}`;
        item.append(sub);
      }
      item.addEventListener("mousedown", (event) => {
        event.preventDefault();
        onPick(candidate);
        close();
      });
      menu.append(item);
    });
    menu.hidden = false;
  };

  input.addEventListener("focus", filterList);
  input.addEventListener("input", () => {
    activeIndex = -1;
    filterList();
  });
  input.addEventListener("keydown", (event) => {
    if (menu.hidden || !current.length) return;
    if (event.key === "ArrowDown") {
      event.preventDefault();
      activeIndex = (activeIndex + 1) % current.length;
      render();
    } else if (event.key === "ArrowUp") {
      event.preventDefault();
      activeIndex = (activeIndex - 1 + current.length) % current.length;
      render();
    } else if (event.key === "Enter" && activeIndex >= 0) {
      event.preventDefault();
      onPick(current[activeIndex]);
      close();
    } else if (event.key === "Escape") {
      close();
    }
  });
  input.addEventListener("blur", () => setTimeout(close, 120));
}

async function openAgentToolModal(existing, onSaved) {
  const editing = Boolean(existing);
  const body = document.createElement("div");
  body.className = "settings-stack";

  const id = document.createElement("input");
  id.className = "modal-input";
  id.placeholder = "內部 id，例如 garden_plan";
  id.value = existing?.id || "";
  if (editing) id.readOnly = true;

  const displayZh = document.createElement("input");
  displayZh.className = "modal-input";
  displayZh.placeholder = "顯示名，例如 花園規劃";
  displayZh.value = existing?.displayZh || "";

  const mcpTool = document.createElement("input");
  mcpTool.className = "modal-input";
  mcpTool.placeholder = "MCP 主工具，例如 mcp__garden-site__garden_plan（一般助理留空）";
  mcpTool.value = existing?.mcpTool || "";

  const keywords = document.createElement("input");
  keywords.className = "modal-input";
  keywords.placeholder = "關鍵字，以逗號或空白分隔";
  keywords.value = Array.isArray(existing?.keywords) ? existing.keywords.join(", ") : "";

  const model = document.createElement("select");
  model.className = "modal-input";
  window.CLItalkModels.aliases().forEach((value) => {
    const opt = document.createElement("option");
    opt.value = value;
    opt.textContent = value;
    model.append(opt);
  });
  model.value = existing?.model || window.CLItalkModels.subagentModel();

  const skill = document.createElement("input");
  skill.className = "modal-input";
  skill.placeholder = "綁定 skill 名稱（可空），例如 garden-site";
  skill.value = existing?.skill || "";

  const direct = makeAgentToolCheckbox(
    "direct（直連）",
    "主 agent 直接跑、不派工（適合快又確定性的工具）",
    existing ? Boolean(existing.direct) : false,
  );
  const general = makeAgentToolCheckbox(
    "general（一般助理）",
    "一般助理：非技能需求用高能力模型",
    existing ? Boolean(existing.general) : false,
  );
  const enabled = makeAgentToolCheckbox(
    "enabled（啟用）",
    "是否啟用此工具",
    existing ? existing.enabled !== false : true,
  );

  body.append(
    makeField("id", id),
    makeField("顯示名", displayZh),
    makeField("MCP 主工具", mcpTool),
    makeField("關鍵字", keywords),
    makeField("模型", model),
    makeField("綁定 skill", skill),
    direct.field,
    general.field,
    enabled.field,
  );

  const actions = document.createElement("div");
  actions.className = "modal-actions";
  const cancel = document.createElement("button");
  cancel.type = "button";
  cancel.textContent = "取消";
  cancel.addEventListener("click", closeModal);
  const save = document.createElement("button");
  save.type = "button";
  save.className = "primary";
  save.textContent = "儲存";
  actions.append(cancel, save);
  body.append(actions);

  save.addEventListener("click", async () => {
    const idValue = id.value.trim();
    const displayValue = displayZh.value.trim();
    if (!idValue || !displayValue) {
      toast("id 與顯示名為必填", "err");
      return;
    }
    const payload = {
      id: idValue,
      displayZh: displayValue,
      mcpTool: mcpTool.value.trim(),
      keywords: keywords.value.split(/[,\s]+/).map((kw) => kw.trim()).filter(Boolean),
      model: model.value,
      skill: skill.value.trim(),
      direct: direct.input.checked,
      general: general.input.checked,
      enabled: enabled.input.checked,
    };
    save.disabled = true;
    const response = await command({ kind: "agentTool.upsert", payload });
    save.disabled = false;
    if (response.ok) {
      applyAgentToolsResponse(response);
      toast(editing ? "已更新工具" : "已新增工具", "ok");
      closeModal();
      onSaved?.();
    } else {
      toast(response.error || "儲存工具失敗", "err");
    }
  });

  const applyCandidate = (candidate) => {
    mcpTool.value = candidate.fullName;
    if (candidate.skill) skill.value = candidate.skill;
    if (!editing && candidate.id) id.value = candidate.id;
    if (!displayZh.value.trim() && candidate.displayZh) displayZh.value = candidate.displayZh;
  };

  showModal(editing ? "編輯派工工具" : "新增派工工具", body);
  setTimeout(() => (editing ? displayZh : id).focus(), 30);

  fetchAgentToolCandidates()
    .then((candidates) => {
      if (!candidates.length) return;
      if (!editing) attachAgentToolTypeahead(id, candidates, applyCandidate);
      attachAgentToolTypeahead(displayZh, candidates, applyCandidate);
    })
    .catch(() => {});
}

function makeAgentToolCheckbox(label, hint, checked) {
  const field = document.createElement("div");
  field.className = "agent-tool-check-field";
  const top = document.createElement("label");
  top.className = "agent-tool-check";
  const input = document.createElement("input");
  input.type = "checkbox";
  input.checked = Boolean(checked);
  const text = document.createElement("span");
  text.textContent = label;
  top.append(input, text);
  const note = document.createElement("p");
  note.className = "agent-tool-check-hint";
  note.textContent = hint;
  field.append(top, note);
  return { field, input };
}

function settingsSection(title, rows) {
  const section = document.createElement("section");
  section.className = "settings-section";
  const h = document.createElement("h3");
  h.textContent = title;
  section.append(h);
  rows.forEach(([key, value]) => {
    const row = document.createElement("div");
    row.className = "settings-info-row";
    row.innerHTML = `<span class="settings-info-key"></span><span class="settings-info-val"></span>`;
    row.querySelector(".settings-info-key").textContent = key;
    row.querySelector(".settings-info-val").textContent = String(value ?? "");
    section.append(row);
  });
  return section;
}

function makePill(text, active) {
  const pill = document.createElement("span");
  pill.className = `agent-pill ${active ? "active" : ""}`;
  pill.textContent = text;
  agentPillsEl.append(pill);
}









async function loadPermissionPolicy() {
  const data = await apiFetch("/api/permission/policy").then((res) => res.json());
  renderPermissionPolicy(data.permission || { mode: "auto" });
}

function renderPermissionPolicy(policy) {
  const mode = policy.mode === "manual" ? "manual" : "auto";
  permissionPolicy.textContent = t(mode === "manual" ? "permission.manual" : "permission.auto");
  permissionPolicy.className = `toolbar-btn permission-${mode}`;
  permissionPolicy.dataset.mode = mode;
}

let everConnected = false;

function connect() {
  const protocol = location.protocol === "https:" ? "wss:" : "ws:";
  const wsSuffix = apiToken ? `?token=${encodeURIComponent(apiToken)}` : "";
  ws = new WebSocket(`${protocol}//${location.host}/ws${wsSuffix}`);
  ws.addEventListener("open", () => {
    setConnection(t("status.connected"), "ok");
    if (everConnected) {
      scheduleAppReload(t("status.connected"));
      return;
    }
    everConnected = true;
  });
  ws.addEventListener("close", async () => {
    setConnection(t("status.reconnecting"), "bad");
    await refreshApiToken({ reloadOnChange: true });
    if (reloadScheduled) return;
    setTimeout(connect, 1000);
  });
  ws.addEventListener("message", (event) => {
    const data = JSON.parse(event.data);
    if (data.type === "snapshot") {
      if (data.member === true) {
        state.memberMode = true;
        if (data.memberSessionId) {
          state.activeSessionId = data.memberSessionId;
          try { persistActiveSelection(); } catch (_) {}
        }
        try { document.body.classList.add("member-mode"); } catch (_) {}
      }
      state.events = data.events || [];
      state.agentEvents = Array.isArray(data.agentEvents) ? data.agentEvents.map(normalizeSessionEvent) : [];
      state.uiRequests = data.uiRequests || [];
      renderStream({ reset: true });
      renderUiRequests();
      if (data.registry) {
        state.sessions = data.registry.sessions || state.sessions;
        state.tasks = data.registry.tasks || state.tasks;
        state.schedules = data.registry.schedules || state.schedules;
        state.butlers = data.registry.butlers || state.butlers;
        state.systemSubsystems = data.registry.systemSubsystems || state.systemSubsystems;
        state.discordSettings = data.registry.discordSettings || state.discordSettings;
        if (Array.isArray(data.registry.agentTools)) state.agentTools = data.registry.agentTools;
        if (data.registry.sessionModels && typeof data.registry.sessionModels === "object") {
          state.sessionModels = data.registry.sessionModels;
        }
      }
      if (Array.isArray(data.tools)) state.tools = data.tools;
      if (data.providerUsage) state.providerUsage = data.providerUsage;
      ensureActiveSession();
      renderAll();
    }
    if (data.type === "event") {
      pushRuntimeEvent(data.event);
      pushAgentEvent(data.agentEvent);
      if (eventTouchesSessions(data.kind)) scheduleSessionReload();
      refreshActiveTranscriptSoon();
    }
    if (data.type === "turn") {
      clearLiveStatusForTurn(data);
      mergeRuntimeEvents(data.events);
      mergeAgentEvents(data.agentEvents);
      refreshActiveTranscriptSoon();
      renderStream();
    }
    if (data.type === "status" && data.status) {
      updateLiveStatus(data.status);
    }
    if (data.type === "agent.partial") {
      upsertStreamingPartial(data);
    }
    if (data.kind === "ui.request" && data.request) {
      state.uiRequests = state.uiRequests.filter((request) => request.id !== data.request.id).concat(data.request);
      renderUiRequests();
    }
    if (data.kind === "ui.resolve" && data.request) {
      state.uiRequests = state.uiRequests.map((request) => (request.id === data.request.id ? data.request : request));
      renderUiRequests();
    }
  });
}

async function preflightMessageSend(sessionId) {
  if (!sessionId) return true;
  const response = await command({ kind: "message.preflight", payload: { sessionId } });
  if (response.providerUsage) {
    state.providerUsage = response.providerUsage;
    renderQuotaPill();
  }
  if (response.switched && response.session?.id) {
    state.activeSessionId = response.session.id;
    await Promise.all([loadEvents(), loadAll()]);
    toast("LLM 額度已切換 session，訊息已保留，請確認後再送出", "err");
    input.focus();
    return false;
  }
  if (!response.ok || response.blocked) {
    await loadAll();
    toast(response.error || "LLM 額度不足，訊息尚未送出", "err");
    input.focus();
    return false;
  }
  return true;
}

async function sendComposerDraft(sessionId, baseText, attachments, options = {}) {
  if (!baseText && attachments.length === 0) return;
  const replyTarget = options.replyTarget || currentReplyTarget(sessionId);
  const restoreQueueDrafts = () => {
    if (options.restoreQueueDrafts) restoreQueuedComposerDrafts(sessionId, options.restoreQueueDrafts);
    else restoreQueuedComposerDraft(sessionId, { baseText, attachments, replyTarget });
  };
  try {
    if (!(await preflightMessageSend(sessionId))) {
      if (options.fromQueue) {
        restoreQueueDrafts();
      }
      return;
    }
  } catch (error) {
    if (options.fromQueue) {
      restoreQueueDrafts();
    }
    toast(error?.message || "額度檢查失敗，訊息尚未送出", "err");
    input.focus();
    return;
  }
  const text = `${buildReplyText(replyTarget)}${baseText || t("composer.defaultAttachment")}${buildAttachmentText(attachments)}`;
  const optimistic = sessionId ? localAgentEvent(sessionId, "user", text, attachments) : null;
  const thinking = sessionId ? localAgentEvent(sessionId, "thinking", t("event.thinking")) : null;
  if (!options.fromQueue) {
    input.value = "";
    state.composerAttachments = [];
    clearReplyTarget(sessionId);
    renderComposerAttachments();
    autosizeComposer();
  }
  if (optimistic || thinking) {
    mergeAgentEvents([optimistic, thinking]);
    renderStream();
  } else {
    renderEvent({ kind: "user", text, timestampMs: Date.now() });
    renderEvent({ kind: "thinking", text: t("event.thinking"), timestampMs: Date.now() });
  }
  setComposerBusy(sessionId, true);
  let completed = false;
  try {
    const payload = Object.assign(sessionId ? { sessionId } : {}, { attachments: attachmentsForPayload(attachments) });
    const response = await command({ kind: "message.send", text, payload });
    removeLocalAgentEvents([optimistic?.id, thinking?.id]);
    clearLiveStatusForTurn(response);
    mergeRuntimeEvents(response.events);
    mergeAgentEvents(response.agentEvents);
    if (response.cancelled) {
      clearLiveStatusForSession(sessionId);
      removeLocalThinkingForSession(sessionId);
      if (response.agentEvent) mergeAgentEvents([response.agentEvent]);
    } else if (!response.ok) {
      showSessionError(sessionId, response.error || response.assistant?.error || "LLM 回合失敗");
    }
    renderStream();
    await loadEvents();
    await loadAll();
    completed = Boolean(response.ok && !response.cancelled);
  } catch (error) {
    removeLocalAgentEvents([optimistic?.id, thinking?.id]);
    clearLiveStatusForSession(sessionId);
    if (!options.fromQueue && state.composerAttachments.length === 0) {
      state.composerAttachments = attachments;
      renderComposerAttachments();
      input.value = baseText;
      if (replyTarget) state.replyTargetBySession[replySessionKey(sessionId)] = replyTarget;
      renderReplyPreview();
      autosizeComposer();
    } else if (options.fromQueue) {
      restoreQueueDrafts();
    }
    showSessionError(sessionId, error?.message || "訊息送出失敗");
  } finally {
    setComposerBusy(sessionId, false);
    const queuedDrafts = completed ? takeAllQueuedComposerDrafts(sessionId) : [];
    if (queuedDrafts.length > 0) {
      const queued = combineQueuedComposerDrafts(queuedDrafts);
      await sendComposerDraft(sessionId, queued.baseText, queued.attachments, {
        fromQueue: true,
        restoreQueueDrafts: queuedDrafts,
      });
      return;
    }
    input.focus();
  }
}

// 送出失敗時把先前清掉的附件放回 composer。
function restoreStreamAttachments(sentAttachments) {
  if (!sentAttachments || !sentAttachments.length) return;
  if (state.composerAttachments.length === 0) {
    state.composerAttachments = sentAttachments.slice();
    renderComposerAttachments();
  }
}

async function sendStreamInput(sessionId, text, attachments = []) {
  input.value = "";
  const sentAttachments = Array.isArray(attachments) ? attachments.slice() : [];
  if (sentAttachments.length) {
    state.composerAttachments = [];
    renderComposerAttachments();
  }
  autosizeComposer();
  const echoView = state.centralStream;
  if (
    echoView &&
    echoView.handle &&
    typeof echoView.handle.echoUser === "function" &&
    echoView.handle.sessionId === sessionId
  ) {
    const echoImages = sentAttachments.filter(
      (a) => a && a.kind === "image" && a.dataUrl,
    );
    const echoText =
      text || (!echoImages.length && sentAttachments.length ? t("composer.defaultAttachment") : "");
    echoView.handle.echoUser(echoText, echoImages, {
      hasAttachments: sentAttachments.length > 0,
    });
  }
  setComposerBusy(sessionId, true);
  try {
    const res = await apiFetch(`/api/session/${encodeURIComponent(sessionId)}/send`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ text, attachments: attachmentsForPayload(sentAttachments) }),
    });
    if (!res || !res.ok) {
      if (res && res.status === 403) toast("這是其他使用者的對話，無法送出", "err");
      else toast("送出失敗", "err");
      input.value = text;
      restoreStreamAttachments(sentAttachments);
      autosizeComposer();
    }
  } catch {
    toast("送出失敗", "err");
    input.value = text;
    restoreStreamAttachments(sentAttachments);
    autosizeComposer();
  } finally {
    setComposerBusy(sessionId, false);
    input.focus();
  }
}

form.addEventListener("submit", (event) => {
  event.preventDefault();
  if (streamJsonEnabled) {
    if (!activeSessionOwnerViewable()) return;
    const sessionId = state.activeSessionId;
    if (!sessionId) return;
    if (isComposerBusy(sessionId)) {
      void stopCurrentTurn(sessionId);
      return;
    }
    const text = (input.value || "").trim();
    const attachments = state.composerAttachments.slice();
    if (!text && attachments.length === 0) return;
    void sendStreamInput(sessionId, text, attachments);
  }
});

input.addEventListener("input", () => {
  autosizeComposer();
  updateComposerBusy();
});
input.addEventListener("keydown", (event) => {
  if (event.key !== "Enter" || event.isComposing) return;
  const mode = composerSendMode();
  const shouldSend =
    mode === "ctrlEnter" ? (event.ctrlKey || event.metaKey) && !event.shiftKey : !event.shiftKey && !event.ctrlKey && !event.metaKey;
  if (shouldSend) {
    event.preventDefault();
    form.requestSubmit();
  }
});
input.addEventListener("paste", async (event) => {
  const files = clipboardFiles(event);
  if (!files.length) return;
  event.preventDefault();
  await addComposerFiles(files);
});
attachmentButton?.addEventListener("click", () => attachmentInput?.click());
attachmentInput?.addEventListener("change", async () => {
  await addComposerFiles(attachmentInput.files);
  attachmentInput.value = "";
});
form.addEventListener("dragover", (event) => {
  if (!event.dataTransfer?.types?.includes("Files")) return;
  event.preventDefault();
  form.classList.add("dragging-attachment");
});
form.addEventListener("dragleave", (event) => {
  if (!(event.relatedTarget instanceof Node) || !form.contains(event.relatedTarget)) {
    form.classList.remove("dragging-attachment");
  }
});
form.addEventListener("drop", async (event) => {
  if (!event.dataTransfer?.files?.length) return;
  event.preventDefault();
  form.classList.remove("dragging-attachment");
  await addComposerFiles(event.dataTransfer.files);
});

health?.addEventListener("click", async () => {
  const data = await apiFetch("/api/health").then((res) => res.json());
  renderEvent({ kind: "health", text: `${data.service} ${data.version} ok=${data.ok}`, timestampMs: Date.now() });
});

refresh?.addEventListener("click", async () => {
  await Promise.all([loadEvents(), loadAll(), loadPermissionPolicy()]);
});

function initAgentbarScrollbar(bar) {
  if (!bar) return;
  let idleTimer = null;
  bar.addEventListener("scroll", () => {
    bar.classList.add("is-scrolling");
    clearTimeout(idleTimer);
    idleTimer = setTimeout(() => {
      bar.classList.remove("is-scrolling");
      idleTimer = null;
    }, 800);
  }, { passive: true });
}
initAgentbarScrollbar(agentbar);

function createModalScrollOverlay(node) {
  const modal = node.closest(".generic-modal");
  const overlays = [];
  const box = node.getBoundingClientRect();
  const frame = modal.getBoundingClientRect();
  const left = box.left - frame.left + node.clientLeft - modal.clientLeft;
  const top = box.top - frame.top + node.clientTop - modal.clientTop;
  for (const axis of ["y", "x"]) {
    const vertical = axis === "y";
    const size = vertical ? node.clientHeight : node.clientWidth;
    const total = vertical ? node.scrollHeight : node.scrollWidth;
    if (!size || total <= size) continue;
    const length = Math.min(size, Math.max(24, size * size / total));
    const scroll = vertical ? node.scrollTop : node.scrollLeft;
    const offset = Math.max(0, Math.min(1, scroll / (total - size))) * (size - length);
    const thumb = document.createElement("span");
    thumb.className = `modal-scroll-overlay modal-scroll-overlay-${axis}`;
    thumb.setAttribute("aria-hidden", "true");
    Object.assign(thumb.style, {
      left: `${vertical ? left + node.clientWidth - 6 : left + offset}px`,
      top: `${vertical ? top + offset : top + node.clientHeight - 6}px`,
      width: `${vertical ? 4 : length}px`,
      height: `${vertical ? length : 4}px`,
    });
    modal.append(thumb);
    overlays.push(thumb);
  }
  return () => overlays.forEach(thumb => thumb.remove());
}

function initModalScrollbars(root) {
  const timers = new WeakMap();
  const overlays = new WeakMap();
  root.addEventListener("scroll", event => {
    const node = event.target;
    if (!node.closest?.(".generic-modal")) return;
    node.classList.add("is-scrolling");
    clearTimeout(timers.get(node));
    overlays.get(node)?.();
    overlays.set(node, createModalScrollOverlay(node));
    timers.set(node, setTimeout(() => {
      node.classList.remove("is-scrolling");
      overlays.get(node)?.();
      overlays.delete(node);
      timers.delete(node);
    }, 800));
  }, {capture: true, passive: true});
}
initModalScrollbars(document);

eventsEl.addEventListener("scroll", updateScrollButton);
eventsEl.addEventListener("click", closeMobileDrawers);
scrollBottom.addEventListener("click", () => {
  eventsEl.scrollTop = eventsEl.scrollHeight;
  updateScrollButton();
});

permissionPolicy.addEventListener("click", async () => {
  const next = permissionPolicy.dataset.mode === "manual" ? "auto" : "manual";
  const data = await command({ kind: "permission.set", payload: { mode: next } });
  if (data.permission) {
    renderPermissionPolicy(data.permission);
    renderAll();
  }
});

searchButton?.addEventListener("click", openSearchModal);
terminalButton?.addEventListener("click", openTerminalModal);
statsButton?.addEventListener("click", openStatsModal);
scheduleButton.addEventListener("click", () =>
  window.CLItalkScheduleModal.open({
    command,
    toast,
    showModal,
    setModalTitle: title => { genericModalTitle.textContent = title; },
    closeModal,
    loadAll,
    settingsSection,
    makeField,
    getSchedules: () => state.schedules,
  })
);
toolsButton.addEventListener("click", openToolsModal);
databaseButton.addEventListener("click", () =>
  window.CLItalkDatabaseModal.open({ command, showModal, t })
);
semanticButton?.addEventListener("click", openSemanticModal);
settingsButton.addEventListener("click", openSettingsModal);
mobileButlers?.addEventListener("click", () => toggleMobileDrawer());
themeButton.addEventListener("click", () => {
  applyTheme(document.documentElement.dataset.theme === "dark" ? "light" : "dark");
});
termFontSizeBtn?.addEventListener("click", cycleTermFontSize);
applyMessageFontSize();
renderTermFontSizeBtn();
taskArchivedToggle.addEventListener("click", () => {
  state.showArchivedTasks = !state.showArchivedTasks;
  renderTasks();
});
addTask.addEventListener("click", openTaskCreateModal);

genericModalClose.addEventListener("click", closeModal);
genericModal.addEventListener("click", (event) => {
  if (event.target === genericModal) closeModal();
});


document.addEventListener("keydown", (event) => {
  if (trapModalTab(event, genericModal)) {
    return;
  }
  const key = event.key.toLowerCase();
  if (event.key === "Escape") {
    closeMobileDrawers();
    if (!genericModal.hidden) {
      closeModal();
      return;
    }
  }
});

initTheme();
try {
  if (sessionStorage.getItem("clitalk:restartToast")) {
    sessionStorage.removeItem("clitalk:restartToast");
    toast("後端已重新啟動，介面已更新", "ok");
  }
} catch {}
apiFetch("/api/config")
  .then((res) => res.json())
  .then((data) => {
    const cfg = data && data.config ? data.config : null;
    window.CLItalkModels.apply(data && data.models);
    streamJsonEnabled = !!(cfg && cfg.streamJsonEnabled);
    state.dataDir = (cfg && cfg.dataDir) || null;
  })
  .catch(() => {
    streamJsonEnabled = false;
  })
  .finally(() => {
    initChatDisplayMode();
    document.body.classList.toggle("stream-json-on", !!streamJsonEnabled);
    startActivityPolling();
  });
applyI18n();
Promise.all([loadEvents(), loadAll(), loadPermissionPolicy()])
  .then(connect)
  .then(() => scrollSessionCardIntoView(state.activeSessionId))
  .catch(() => setConnection(t("status.bootFailed"), "bad"));

apiFetch("/api/health")
  .then((res) => res.json())
  .then((data) => {
    const versionEl = el("bottomVersion");
    if (versionEl && data?.version) {
      versionEl.textContent = `CliTalkAgent Web 介面 · v${data.version}`;
    }
  })
  .catch(() => {});

setInterval(loadUiRequests, 5000);
setInterval(checkFrontendVersion, 60000);
document.addEventListener("visibilitychange", () => {
  if (document.visibilityState === "visible") void checkFrontendVersion();
});
