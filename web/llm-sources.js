(function (global) {
  "use strict";

  const POLL_INTERVAL_MS = 4000;
  const POLL_TIMEOUT_MS = 180000;

  const PROVIDERS = [
    {
      id: "claude",
      name: "Claude",
      desc: "Claude Code CLI。可用平常的登入，也可以另外加受管帳號或 Anthropic 相容 API。",
      allowApiKey: true,
    },
    {
      id: "codex",
      name: "Codex",
      desc: "OpenAI Codex CLI。選中的系統或受管帳號會套用到 Codex session。",
      allowApiKey: false,
    },
  ];

  const KIND_LABELS = {
    system: "系統預設",
    account: "受管帳號",
    apiKey: "API",
  };

  const controllers = new WeakMap();
  let datalistSeq = 0;

  function h(tag, className, text) {
    const node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = String(text);
    return node;
  }

  function button(label, className) {
    const node = h("button", className || "", label);
    node.type = "button";
    return node;
  }

  function providerName(provider) {
    const found = PROVIDERS.find((item) => item.id === provider);
    return found ? found.name : String(provider || "");
  }

  function formatTime(ms) {
    const value = Number(ms);
    if (!Number.isFinite(value) || value <= 0) return "";
    const date = new Date(value);
    return Number.isNaN(date.getTime()) ? "" : date.toLocaleString();
  }

  // 把 ISO 字串、秒或毫秒的重置時間統一換成毫秒。
  function parseResetTime(value) {
    if (value == null || value === "") return NaN;
    if (typeof value === "number" || /^\d+(\.\d+)?$/.test(String(value))) {
      const num = Number(value);
      return num < 1e12 ? num * 1000 : num;
    }
    return Date.parse(String(value));
  }

  function resetText(value) {
    const time = parseResetTime(value);
    if (!Number.isFinite(time)) return "";
    const diff = time - Date.now();
    if (diff <= -60000) return "已過重置時間";
    if (diff <= 0) return "即將重置";
    const minutes = Math.max(1, Math.round(diff / 60000));
    if (minutes >= 1440) {
      const hours = Math.floor((minutes % 1440) / 60);
      return `${Math.floor(minutes / 1440)} 天${hours ? ` ${hours} 小時` : ""}後重置`;
    }
    if (minutes >= 60) {
      const rest = minutes % 60;
      return `${Math.floor(minutes / 60)} 小時${rest ? ` ${rest} 分` : ""}後重置`;
    }
    return `${minutes} 分後重置`;
  }

  function usageTone(utilization) {
    if (utilization < 70) return "ok";
    if (utilization < 90) return "warn";
    return "bad";
  }

  function statusOf(source) {
    return (source && source.status) || {};
  }

  // 回傳帳號身分指紋字串，用來比對登入前後是否換了帳號。
  function identityFingerprint(status) {
    const st = status || {};
    return [st.email, st.orgName, st.plan, st.authMethod].map((item) => item || "").join("|");
  }

  function friendlyError(message, fallback) {
    const text = message || fallback || "操作失敗";
    if (/unknown protocol kind/i.test(text)) {
      return "後端尚未支援 LLM 來源管理（需要更新並重啟後端）。";
    }
    return text;
  }

  function sortSources(list, fallbackOrder) {
    const order = new Map((Array.isArray(fallbackOrder) ? fallbackOrder : []).map((id, index) => [id, index]));
    const rank = { system: 0, account: 1, apiKey: 2 };
    return list.slice().sort((a, b) => {
      const aOrder = order.has(a.id) ? order.get(a.id) : Number.MAX_SAFE_INTEGER;
      const bOrder = order.has(b.id) ? order.get(b.id) : Number.MAX_SAFE_INTEGER;
      if (aOrder !== bOrder) return aOrder - bOrder;
      const byKind = (rank[a.kind] ?? 9) - (rank[b.kind] ?? 9);
      if (byKind) return byKind;
      return (Number(a.createdAt) || 0) - (Number(b.createdAt) || 0);
    });
  }

  function rotationStatus(source, usage) {
    const st = statusOf(source);
    if (source && source.blocked) {
      const at = formatTime(source.blockedUntilMs);
      return { label: at ? `額度封鎖 · 預計恢復 ${at}` : "額度封鎖", tone: "err" };
    }
    if (source && source.fallbackEnabled === false) return { label: "輪替暫停", tone: "muted" };
    if (st.loggedIn === false) return { label: "未登入", tone: "err" };
    if (usage && usage.stale) return { label: "資料過期", tone: "warn" };
    if (source && source.inUseByAssistants) return { label: "使用中", tone: "ok" };
    return { label: "待命", tone: "accent" };
  }

  function moveAvailability(source, sources, fallbackOrder) {
    const ordered = sortSources(
      sources.filter(
        (item) =>
          item.provider === source.provider &&
          (item.kind === "system" || item.kind === "account") &&
          item.fallbackEnabled !== false,
      ),
      fallbackOrder,
    );
    const index = ordered.findIndex((item) => item.id === source.id);
    return { up: index > 0, down: index >= 0 && index < ordered.length - 1 };
  }

  function createController(deps) {
    const state = {
      loaded: false,
      loadError: "",
      sources: [],
      defaults: {},
      fallbackOrder: [],
      modelKeys: [],
      sourceUsage: new Map(),
      checking: new Set(),
      checkErrors: new Map(),
      busy: new Map(),
      pending: new Map(),
      tests: new Map(),
      models: new Map(),
      editor: null,
      disposed: false,
    };

    const root = h("div", "llm-sources");
    const notice = h(
      "p",
      "llm-notice",
      "自動輪替會先依首選 provider 的帳號順序選用，再跨到另一個 provider；尚未執行工具或產生有效回覆的訊息會自動接續，其他情況會保留訊息並提示確認後重新送出。",
    );
    notice.setAttribute("role", "note");
    const loadErrorEl = h("p", "llm-load-error");
    loadErrorEl.hidden = true;
    root.append(notice, loadErrorEl);

    const views = new Map();
    PROVIDERS.forEach((provider) => {
      const view = buildProviderSection(provider);
      views.set(provider.id, view);
      root.append(view.section);
    });

    async function call(body) {
      try {
        const response = await deps.command(body);
        if (response && typeof response === "object") return response;
        return { ok: false, error: "後端回應格式不正確" };
      } catch (error) {
        return { ok: false, error: (error && error.message) || "無法連線到後端" };
      }
    }

    function toast(text, kind) {
      if (state.disposed) return;
      try {
        deps.toast(text, kind || "");
      } catch {
      }
    }

    function findSource(id) {
      return state.sources.find((item) => item.id === id) || null;
    }

    function sourcesFor(provider) {
      return sortSources(
        state.sources.filter((item) => item.provider === provider),
        state.fallbackOrder,
      );
    }

    function usageFor(provider) {
      let snapshot = null;
      try {
        snapshot = typeof deps.getProviderUsage === "function" ? deps.getProviderUsage() : null;
      } catch {
        snapshot = null;
      }
      const list = Array.isArray(snapshot) ? snapshot : snapshot && Array.isArray(snapshot.providers) ? snapshot.providers : [];
      return list.find((item) => item && item.provider === provider) || null;
    }

    function applyList(response) {
      if (Array.isArray(response.llmSources)) state.sources = response.llmSources;
      if (response.defaults && typeof response.defaults === "object") state.defaults = response.defaults;
      if (Array.isArray(response.fallbackOrder)) state.fallbackOrder = response.fallbackOrder.slice();
      if (Array.isArray(response.modelAliases)) state.modelKeys = response.modelAliases.slice();
    }

    // 模型對照的別名清單由後端提供（llmSources 回應的 modelAliases）。
    function modelKeys() {
      return state.modelKeys;
    }

    function applySource(source) {
      if (!source || !source.id) return;
      const index = state.sources.findIndex((item) => item.id === source.id);
      if (index >= 0) state.sources[index] = source;
      else state.sources.push(source);
    }

    function setBusy(id, action) {
      state.busy.set(id, action);
      renderAll();
    }

    function clearBusy(id) {
      state.busy.delete(id);
    }

    function buildProviderSection(provider) {
      const section = h("section", "settings-section llm-provider");
      section.dataset.provider = provider.id;
      const head = h("div", "llm-provider-head");
      const titleBox = h("div", "llm-provider-title");
      titleBox.append(h("h3", "", provider.name), h("p", "settings-hint", provider.desc));
      const toolbar = h("div", "llm-toolbar");
      const addAccount = button("+ 新增帳號");
      addAccount.disabled = true;
      addAccount.addEventListener("click", () => openAccountForm(provider.id));
      toolbar.append(addAccount);
      if (provider.allowApiKey) {
        const addApi = button("+ 新增 API 來源");
        addApi.disabled = true;
        addApi.addEventListener("click", () => openApiEditor(provider.id, null));
        toolbar.append(addApi);
      }
      head.append(titleBox, toolbar);
      const formSlot = h("div", "llm-form-slot");
      const list = h("div", "llm-list");
      list.append(h("p", "settings-hint", "讀取中…"));
      section.append(head, formSlot, list);
      return { section, toolbar, formSlot, list, cards: new Map() };
    }

    function renderAll() {
      if (state.disposed) return;
      loadErrorEl.hidden = !state.loadError;
      loadErrorEl.textContent = state.loadError || "";
      views.forEach((view) => {
        view.toolbar.querySelectorAll("button").forEach((node) => {
          node.disabled = !state.loaded;
        });
      });
      PROVIDERS.forEach((provider) => renderProvider(provider));
    }

    function renderProvider(provider) {
      const view = views.get(provider.id);
      const { list } = view;
      if (!state.loaded) {
        if (state.loadError) {
          list.replaceChildren(h("p", "settings-hint", "無法讀取來源清單。"));
          view.cards.clear();
        }
        return;
      }
      const items = sourcesFor(provider.id);
      const wanted = [];
      items.forEach((source) => {
        const signature = cardSignature(source);
        let record = view.cards.get(source.id);
        if (!record || record.signature !== signature) {
          const card = buildCard(source);
          if (record && record.el.parentNode) record.el.replaceWith(card);
          record = { el: card, signature };
          view.cards.set(source.id, record);
        }
        wanted.push(record.el);
        const editor = state.editor;
        if (editor && editor.mode === "edit" && editor.id === source.id) wanted.push(editor.el);
      });
      Array.from(view.cards.keys()).forEach((id) => {
        if (!items.some((item) => item.id === id)) {
          view.cards.get(id).el.remove();
          view.cards.delete(id);
        }
      });
      if (!items.length) wanted.push(view.emptyHint || (view.emptyHint = h("p", "settings-hint", "尚無來源。")));
      Array.from(list.children).forEach((child) => {
        if (!wanted.includes(child)) child.remove();
      });
      wanted.forEach((node, index) => {
        if (list.children[index] !== node) list.insertBefore(node, list.children[index] || null);
      });
    }

    function cardSignature(source) {
      const pending = state.pending.get(source.id);
      const editor = state.editor;
      return JSON.stringify([
        source,
        state.checking.has(source.id),
        state.checkErrors.get(source.id) || "",
        state.busy.get(source.id) || "",
        pending ? [true, pending.lastError || ""] : false,
        state.tests.get(source.id) || null,
        source.kind === "system" ? usageFor(source.provider) : null,
        state.sourceUsage.get(source.id) || null,
        state.fallbackOrder,
        !!(editor && editor.mode === "edit" && editor.id === source.id),
      ]);
    }

    function buildCard(source) {
      const st = statusOf(source);
      const card = h("article", "llm-card");
      card.dataset.sourceId = source.id;
      if (source.isDefault) card.classList.add("is-default");
      if (source.blocked) card.classList.add("is-blocked");
      if (st.loggedIn === false) card.classList.add("needs-login");
      const busy = state.busy.has(source.id);

      const head = h("div", "llm-card-head");
      const label = h("strong", "llm-card-label", source.label || source.id);
      if (source.managedDir) label.title = source.managedDir;
      head.append(label, h("span", `llm-badge llm-badge-kind kind-${source.kind}`, KIND_LABELS[source.kind] || source.kind));
      if (source.isDefault) head.append(h("span", "llm-badge accent", "選用中"));
      if (source.inUseByAssistants) head.append(h("span", "llm-badge ok", "助理使用中"));
      if (source.kind === "system" || source.kind === "account") {
        const rotation = rotationStatus(source, state.sourceUsage.get(source.id) || usageFor(source.provider));
        head.append(h("span", `llm-badge ${rotation.tone}`, rotation.label));
      }
      if (st.loggedIn === false) head.append(h("span", "llm-badge err", "需要登入"));
      if (st.duplicateOf) {
        const dup = h("span", "llm-badge warn", "重複帳號");
        const other = findSource(st.duplicateOf);
        dup.title = `與「${other ? other.label || other.id : st.duplicateOf}」登入的是同一個帳號`;
        head.append(dup);
      }
      if (state.checking.has(source.id)) head.append(h("span", "llm-badge muted", "檢查中…"));
      card.append(head);

      const details = h("div", "llm-card-details");
      detailParts(source).forEach((part) => {
        const span = h("span", part.tone ? `llm-detail ${part.tone}` : "llm-detail", part.text);
        details.append(span);
      });
      if (details.childNodes.length) card.append(details);
      if (source.kind === "apiKey") {
        card.append(h("div", "llm-card-details llm-card-models", modelMapSummary(source.modelMap)));
      }

      if (source.kind === "system" || source.kind === "account") {
        const usage = buildUsage(state.sourceUsage.get(source.id) || (source.kind === "system" ? usageFor(source.provider) : null));
        if (usage) card.append(usage);
      }

      const meta = h("div", "llm-card-meta");
      const checked = formatTime(st.checkedAt);
      meta.append(h("span", "", checked ? `上次檢查：${checked}` : "尚未檢查"));
      if (st.error) meta.append(h("span", "llm-card-error", st.error));
      const callError = state.checkErrors.get(source.id);
      if (callError) meta.append(h("span", "llm-card-error", `檢查失敗：${callError}`));
      card.append(meta);

      const test = state.tests.get(source.id);
      if (test) card.append(buildTestResult(test, source));

      const pending = state.pending.get(source.id);
      if (pending) {
        const box = h("div", "llm-pending");
        box.setAttribute("role", "status");
        box.append(h("span", "llm-spinner"), h("span", "llm-pending-text", "登入視窗已在伺服器電腦上開啟，完成登入後會自動偵測…（最多等 3 分鐘）"));
        const cancel = button("取消等待");
        cancel.addEventListener("click", () => {
          stopLoginWait(source.id);
          renderAll();
        });
        box.append(cancel);
        if (pending.lastError) box.append(h("span", "llm-card-error", pending.lastError));
        card.append(box);
      }

      const actions = h("div", "llm-card-actions");
      if (!source.isDefault) {
        const setDefault = button("設為首選");
        setDefault.addEventListener("click", () => doSetDefault(source.id));
        actions.append(setDefault);
      }
      if (source.kind === "system" || source.kind === "account") {
        const login = button(st.loggedIn === true ? "重新登入" : "登入");
        login.addEventListener("click", () => doLogin(source.id));
        const check = button("立即檢查");
        check.disabled = state.checking.has(source.id);
        check.addEventListener("click", () => doCheck(source.id, { silent: false }));
        const rotation = button(source.fallbackEnabled === false ? "加入輪替" : "暫停輪替");
        rotation.addEventListener("click", () => doSetFallbackEnabled(source.id, source.fallbackEnabled === false));
        const movement = moveAvailability(source, state.sources, state.fallbackOrder);
        const up = button("上移");
        up.disabled = !movement.up;
        up.addEventListener("click", () => doMoveFallback(source.id, "up"));
        const down = button("下移");
        down.disabled = !movement.down;
        down.addEventListener("click", () => doMoveFallback(source.id, "down"));
        actions.append(login, check, rotation, up, down);
      }
      if (source.kind === "apiKey") {
        const editing = !!(state.editor && state.editor.mode === "edit" && state.editor.id === source.id);
        const edit = button(editing ? "收起編輯" : "編輯");
        edit.addEventListener("click", () => {
          if (editing) closeEditor();
          else openApiEditor(source.provider, source.id);
        });
        const testButton = button(state.busy.get(source.id) === "test" ? "測試中…" : "測試連線");
        testButton.addEventListener("click", () => doTest(source.id));
        actions.append(edit, testButton);
      }
      if (source.kind === "account" || source.kind === "apiKey") {
        const remove = button("移除", "llm-danger");
        remove.addEventListener("click", () => doRemove(source.id));
        actions.append(remove);
      }
      if (busy) {
        actions.querySelectorAll("button").forEach((node) => {
          node.disabled = true;
        });
      }
      card.append(actions);
      return card;
    }

    function detailParts(source) {
      const st = statusOf(source);
      const parts = [];
      if (source.kind === "apiKey") {
        parts.push({ text: source.baseUrl || "https://api.anthropic.com（預設）" });
        parts.push({ text: source.authStyle === "bearer" ? "Authorization: Bearer" : "x-api-key" });
        parts.push({ text: source.keySet ? "金鑰：已設定" : "金鑰：未設定", tone: source.keySet ? "" : "warn" });
        return parts;
      }
      if (source.kind === "system") {
        if (st.installed === false) parts.push({ text: "未安裝", tone: "err" });
        else if (st.version) parts.push({ text: `版本 ${st.version}` });
        else if (st.installed === true) parts.push({ text: "已安裝" });
      }
      if (st.loggedIn === true) {
        const identity = [st.email, st.orgName, st.plan].filter(Boolean);
        if (identity.length) identity.forEach((text) => parts.push({ text }));
        else parts.push({ text: st.authMethod ? `已登入（${st.authMethod}）` : "已登入" });
      } else if (st.loggedIn === false) {
        parts.push({ text: "尚未登入", tone: "err" });
      } else if (!st.checkedAt && !state.checking.has(source.id)) {
        parts.push({ text: "登入狀態未知" });
      }
      return parts;
    }

    function modelMapSummary(modelMap) {
      const map = modelMap || {};
      const keys = modelKeys().length ? modelKeys() : Object.keys(map);
      const pairs = keys.filter((key) => map[key]).map((key) => `${key} → ${map[key]}`);
      return pairs.length ? `模型對照：${pairs.join("、")}` : "模型對照：沿用原名";
    }

    // 回傳用量窗口 [名稱, 窗口] 清單；優先用 windows，否則退回 fiveHour／sevenDay。
    function usageWindows(entry) {
      const usable = (win) => win && typeof win.utilization === "number";
      if (Array.isArray(entry.windows) && entry.windows.length) {
        return entry.windows.filter(usable).map((win) => [win.label || win.key || "", win]);
      }
      return [
        ["5 小時", entry.fiveHour],
        ["7 天", entry.sevenDay],
      ].filter(([, win]) => usable(win));
    }

    // 建立用量過期／查詢失敗的提示；兩者皆無則回傳 null。
    function buildUsageStale(entry) {
      if (!entry.stale && !entry.lastError) return null;
      const box = h("div", "llm-card-meta");
      if (entry.stale) {
        const at = formatTime(entry.fetchedAt);
        box.append(h("span", "llm-detail warn", at ? `用量資料已過期（上次成功查詢：${at}）` : "用量資料已過期"));
      }
      if (entry.lastError) box.append(h("span", "llm-card-error", `查詢失敗：${entry.lastError}`));
      return box;
    }

    function buildUsage(entry) {
      if (!entry) return null;
      const windows = usageWindows(entry);
      const stale = buildUsageStale(entry);
      if (!windows.length) return stale;
      const box = h("div", "llm-usage");
      windows.forEach(([name, win]) => {
        const pct = Math.max(0, Math.min(100, win.utilization));
        const tone = usageTone(pct);
        const row = h("div", `llm-usage-row ${tone}`);
        const track = h("span", "llm-usage-track");
        track.setAttribute("role", "meter");
        track.setAttribute("aria-label", `${name}用量`);
        track.setAttribute("aria-valuemin", "0");
        track.setAttribute("aria-valuemax", "100");
        track.setAttribute("aria-valuenow", String(Math.round(pct)));
        const fill = h("span", "llm-usage-fill");
        fill.style.width = `${pct}%`;
        track.append(fill);
        const info = h("span", "llm-usage-info", `${Math.round(pct)}%`);
        const reset = resetText(win.resetsAt);
        if (reset) {
          info.textContent = `${Math.round(pct)}% · ${reset}`;
          const at = parseResetTime(win.resetsAt);
          if (Number.isFinite(at)) info.title = `重置時間：${new Date(at).toLocaleString()}`;
        }
        row.append(h("span", "llm-usage-name", name), track, info);
        box.append(row);
      });
      if (stale) box.append(stale);
      return box;
    }

    function buildTestResult(test, source) {
      const box = h("div", `llm-test ${test.ok ? "ok" : "err"}`);
      const parts = [test.ok ? "連線成功" : "連線失敗"];
      if (test.httpStatus) parts.push(`HTTP ${test.httpStatus}`);
      const models = Array.isArray(test.models) ? test.models : [];
      if (models.length) parts.push(`${models.length} 個模型`);
      box.append(h("strong", "", parts.join(" · ")));
      if (test.message) box.append(h("span", "", test.message));
      if (models.length) {
        const shown = models.slice(0, 6).join("、");
        const more = models.length > 6 ? ` 等 ${models.length} 個` : "";
        box.append(h("span", "llm-test-models", `模型：${shown}${more}`));
        const editing = state.editor && state.editor.id === source.id;
        if (!editing) box.append(h("span", "", "按「編輯」可從清單挑選模型對照。"));
      }
      return box;
    }

    async function loadList() {
      const response = await call({ kind: "llmSource.list" });
      if (state.disposed) return;
      if (!response.ok) {
        state.loadError = `LLM 來源讀取失敗：${friendlyError(response.error, "未知錯誤")}`;
        renderAll();
        return;
      }
      state.loadError = "";
      state.loaded = true;
      applyList(response);
      renderAll();
      state.sources
        .filter((item) => item.kind === "system")
        .forEach((item) => doCheck(item.id, { silent: true }));
    }

    async function doCheck(id, options) {
      const silent = !!(options && options.silent);
      if (state.checking.has(id)) return;
      const source = findSource(id);
      if (!source) return;
      state.checking.add(id);
      renderAll();
      const usageRefresh = !silent
        ? call({ kind: "llmSource.usage", payload: { id, forceRefresh: true } })
        : null;
      const response = await call({ kind: "llmSource.check", payload: { id } });
      if (usageRefresh) {
        const usageResponse = await usageRefresh;
        if (usageResponse && usageResponse.ok && usageResponse.usage) {
          state.sourceUsage.set(id, usageResponse.usage);
        }
      }
      state.checking.delete(id);
      if (state.disposed) return;
      if (!response.ok) {
        const message = friendlyError(response.error, "檢查失敗");
        state.checkErrors.set(id, message);
        if (!silent) toast(message, "err");
        renderAll();
        return;
      }
      state.checkErrors.delete(id);
      applySource(response.source);
      renderAll();
      if (!silent) {
        const updated = findSource(id) || source;
        toast(`已檢查「${updated.label || id}」`, "ok");
      }
    }

    async function doSetDefault(id) {
      const source = findSource(id);
      if (!source) return;
      setBusy(id, "setDefault");
      const response = await call({ kind: "llmSource.setDefault", payload: { provider: source.provider, id } });
      clearBusy(id);
      if (state.disposed) return;
      if (!response.ok) {
        toast(friendlyError(response.error, "設為選用失敗"), "err");
        renderAll();
        return;
      }
      applyList(response);
      renderAll();
      toast(`${providerName(source.provider)} 的選用來源已改為「${source.label || id}」`, "ok");
    }

    async function doSetFallbackEnabled(id, enabled) {
      const source = findSource(id);
      if (!source) return;
      setBusy(id, "rotation");
      const response = await call({ kind: "llmSource.setFallbackEnabled", payload: { id, enabled } });
      clearBusy(id);
      if (state.disposed) return;
      if (!response.ok) {
        toast(friendlyError(response.error, "更新輪替狀態失敗"), "err");
        renderAll();
        return;
      }
      applyList(response);
      renderAll();
      toast(enabled ? `「${source.label || id}」已加入輪替` : `「${source.label || id}」已暫停輪替`, "ok");
    }

    async function doMoveFallback(id, direction) {
      const source = findSource(id);
      if (!source) return;
      setBusy(id, "move");
      const response = await call({ kind: "llmSource.moveFallback", payload: { id, direction } });
      clearBusy(id);
      if (state.disposed) return;
      if (!response.ok) {
        toast(friendlyError(response.error, "調整輪替順序失敗"), "err");
        renderAll();
        return;
      }
      applyList(response);
      renderAll();
    }

    async function doLogin(id) {
      const source = findSource(id);
      if (!source) return;
      const st = statusOf(source);
      const wasLoggedIn = st.loggedIn === true;
      const fingerprint = identityFingerprint(st);
      const credentialsUpdatedAt = Number(st.credentialsUpdatedAt) || 0;
      setBusy(id, "login");
      const response = await call({ kind: "llmSource.login", payload: { id } });
      clearBusy(id);
      if (state.disposed) return;
      if (!response.ok) {
        toast(friendlyError(response.error, "開啟登入視窗失敗"), "err");
        renderAll();
        return;
      }
      if (response.source) applySource(response.source);
      if (response.launched === false) {
        toast(response.warning || "無法開啟登入視窗", "err");
        renderAll();
        return;
      }
      if (response.warning) toast(response.warning, "");
      startLoginWait(id, { wasLoggedIn, fingerprint, credentialsUpdatedAt });
    }

    function startLoginWait(id, info) {
      stopLoginWait(id);
      const entry = {
        startedAt: Date.now(),
        wasLoggedIn: !!info.wasLoggedIn,
        fingerprint: info.fingerprint || "",
        credentialsUpdatedAt: info.credentialsUpdatedAt || 0,
        sawLoggedOut: false,
        inFlight: false,
        lastError: "",
        timer: null,
      };
      entry.timer = setInterval(() => pollLogin(id, entry), POLL_INTERVAL_MS);
      state.pending.set(id, entry);
      renderAll();
    }

    function stopLoginWait(id) {
      const entry = state.pending.get(id);
      if (!entry) return;
      clearInterval(entry.timer);
      state.pending.delete(id);
    }

    async function pollLogin(id, entry) {
      if (state.pending.get(id) !== entry) {
        clearInterval(entry.timer);
        return;
      }
      if (state.disposed || !root.isConnected) {
        dispose();
        return;
      }
      const source = findSource(id);
      if (!source) {
        stopLoginWait(id);
        renderAll();
        return;
      }
      if (Date.now() - entry.startedAt > POLL_TIMEOUT_MS) {
        stopLoginWait(id);
        renderAll();
        toast(
          entry.wasLoggedIn
            ? `「${source.label || id}」沒有偵測到登入變更；若已完成登入，可按「檢查」更新狀態`
            : `等待「${source.label || id}」登入逾時；完成登入後可按「檢查」更新狀態`,
          "",
        );
        return;
      }
      if (entry.inFlight) return;
      entry.inFlight = true;
      const response = await call({ kind: "llmSource.check", payload: { id } });
      entry.inFlight = false;
      if (state.disposed || state.pending.get(id) !== entry) return;
      if (!response.ok) {
        entry.lastError = friendlyError(response.error, "登入狀態檢查失敗");
        renderAll();
        return;
      }
      entry.lastError = "";
      state.checkErrors.delete(id);
      applySource(response.source);
      const st = statusOf(response.source || findSource(id));
      if (st.loggedIn === false) entry.sawLoggedOut = true;
      const credentialsRenewed = (Number(st.credentialsUpdatedAt) || 0) > entry.credentialsUpdatedAt;
      const done =
        st.loggedIn === true &&
        (!entry.wasLoggedIn ||
          credentialsRenewed ||
          entry.sawLoggedOut ||
          identityFingerprint(st) !== entry.fingerprint);
      if (done) {
        stopLoginWait(id);
        const label = (response.source && response.source.label) || source.label || id;
        toast(`「${label}」已登入${st.email ? `：${st.email}` : ""}`, "ok");
      }
      renderAll();
    }

    async function doTest(id) {
      const source = findSource(id);
      if (!source) return;
      setBusy(id, "test");
      refreshEditorButtons();
      const response = await call({ kind: "llmSource.test", payload: { id } });
      clearBusy(id);
      if (state.disposed) return;
      refreshEditorButtons();
      if (!response.ok) {
        toast(friendlyError(response.error, "測試連線失敗"), "err");
        renderAll();
        return;
      }
      if (response.source) applySource(response.source);
      const test = response.test && typeof response.test === "object" ? response.test : { ok: false, message: "後端未回傳測試結果" };
      state.tests.set(id, test);
      const models = Array.isArray(test.models) ? test.models.filter((item) => typeof item === "string" && item) : [];
      if (models.length) {
        state.models.set(id, models);
        fillEditorDatalist();
      }
      renderAll();
      const label = (response.source && response.source.label) || source.label || id;
      if (test.ok) toast(`「${label}」連線成功${models.length ? `，找到 ${models.length} 個模型` : ""}`, "ok");
      else toast(`「${label}」連線失敗${test.message ? `：${test.message}` : ""}`, "err");
    }

    async function doRemove(id) {
      const source = findSource(id);
      if (!source || source.kind === "system") return;
      const name = source.label || id;
      const consequence = source.kind === "account" ? "會刪除這個帳號的登入資料目錄。" : "會刪除這個來源與它的金鑰。";
      const fallback = source.isDefault
        ? `\n它是 ${providerName(source.provider)} 目前的選用來源，移除後會改回系統預設。`
        : "";
      if (!global.confirm(`確定移除「${name}」？\n${consequence}${fallback}\n此動作無法復原。`)) return;
      setBusy(id, "remove");
      const response = await call({ kind: "llmSource.remove", payload: { id }, confirm: true });
      clearBusy(id);
      if (state.disposed) return;
      if (!response.ok) {
        toast(friendlyError(response.error, "移除失敗"), "err");
        renderAll();
        return;
      }
      stopLoginWait(id);
      state.tests.delete(id);
      state.models.delete(id);
      state.sourceUsage.delete(id);
      state.checkErrors.delete(id);
      if (state.editor && state.editor.id === id) closeEditor({ skipRender: true });
      if (Array.isArray(response.llmSources)) applyList(response);
      else state.sources = state.sources.filter((item) => item.id !== id);
      renderAll();
      toast(`已移除「${name}」`, "ok");
    }

    function closeEditor(options) {
      const editor = state.editor;
      if (!editor) return;
      if (editor.refs && editor.refs.key) editor.refs.key.value = "";
      editor.el.remove();
      state.editor = null;
      if (!(options && options.skipRender)) renderAll();
    }

    function nextLabel(provider, base) {
      const labels = new Set(sourcesFor(provider).map((item) => item.label));
      if (base === "帳號") {
        let n = 2;
        while (labels.has(`帳號 ${n}`)) n += 1;
        return `帳號 ${n}`;
      }
      if (!labels.has(base)) return base;
      let n = 2;
      while (labels.has(`${base} ${n}`)) n += 1;
      return `${base} ${n}`;
    }

    function field(labelText, control, hint) {
      const wrap = h("label", "modal-field");
      wrap.append(h("span", "", labelText), control);
      if (hint) wrap.append(h("p", "settings-hint", hint));
      return wrap;
    }

    function textInput(value, placeholder) {
      const input = h("input", "modal-input");
      input.type = "text";
      input.autocomplete = "off";
      input.spellcheck = false;
      input.value = value || "";
      if (placeholder) input.placeholder = placeholder;
      return input;
    }

    function openAccountForm(provider) {
      if (!state.loaded) return;
      const current = state.editor;
      if (current && current.type === "account" && current.provider === provider) {
        current.refs.label.focus();
        return;
      }
      closeEditor();
      const view = views.get(provider);
      const el = h("div", "llm-form");
      el.append(
        h("h4", "llm-form-title", `新增 ${providerName(provider)} 受管帳號`),
        h("p", "settings-hint", "會在伺服器上建立一個獨立的登入資料目錄，接著開啟登入視窗讓你登入另一個帳號。"),
      );
      const label = textInput(nextLabel(provider, "帳號"), "例如：公司帳號");
      el.append(field("名稱", label));
      const actions = h("div", "modal-actions");
      const cancel = button("取消");
      const create = button("建立並登入", "primary");
      actions.append(cancel, create);
      el.append(actions);
      state.editor = { type: "account", mode: "create", provider, id: null, el, refs: { label, save: create } };
      cancel.addEventListener("click", () => closeEditor());
      create.addEventListener("click", () => submitAccountForm());
      label.addEventListener("keydown", (event) => {
        if (event.key === "Enter") {
          event.preventDefault();
          submitAccountForm();
        }
      });
      view.formSlot.replaceChildren(el);
      renderAll();
      label.focus();
      label.select();
    }

    async function submitAccountForm() {
      const editor = state.editor;
      if (!editor || editor.type !== "account" || editor.refs.save.disabled) return;
      const label = editor.refs.label.value.trim();
      if (!label) {
        toast("請填寫名稱", "err");
        editor.refs.label.focus();
        return;
      }
      editor.refs.save.disabled = true;
      const response = await call({
        kind: "llmSource.upsert",
        payload: { provider: editor.provider, kind: "account", label },
      });
      if (state.disposed) return;
      editor.refs.save.disabled = false;
      if (!response.ok) {
        toast(friendlyError(response.error, "新增帳號失敗"), "err");
        return;
      }
      applyList(response);
      applySource(response.source);
      if (state.editor === editor) closeEditor({ skipRender: true });
      renderAll();
      const created = response.source && response.source.id;
      if (!created) {
        toast("帳號已建立，但後端未回傳來源 id；請在清單上按「登入」", "err");
        return;
      }
      toast(`已建立「${label}」，正在開啟登入視窗…`, "ok");
      doLogin(created);
    }

    function openApiEditor(provider, id) {
      if (!state.loaded) return;
      const source = id ? findSource(id) : null;
      if (id && !source) return;
      const current = state.editor;
      if (current && current.type === "apiKey" && current.id === (id || null)) {
        current.refs.label.focus();
        return;
      }
      closeEditor({ skipRender: true });
      const view = views.get(provider);
      const el = h("div", source ? "llm-form llm-form-inline" : "llm-form");
      el.append(h("h4", "llm-form-title", source ? `編輯 API 來源：${source.label || source.id}` : "新增 Anthropic 相容 API 來源"));

      const label = textInput(source ? source.label : nextLabel(provider, "API 來源"), "例如：公司 Gateway");
      const baseUrl = textInput(source ? source.baseUrl : "", "https://api.anthropic.com");
      baseUrl.type = "url";
      const authStyle = h("select", "modal-input");
      [
        ["x-api-key", "x-api-key（ANTHROPIC_API_KEY）"],
        ["bearer", "Authorization: Bearer（ANTHROPIC_AUTH_TOKEN）"],
      ].forEach(([value, text]) => {
        const option = h("option", "", text);
        option.value = value;
        authStyle.append(option);
      });
      authStyle.value = source && source.authStyle === "bearer" ? "bearer" : "x-api-key";

      datalistSeq += 1;
      const datalist = h("datalist");
      datalist.id = `llm-models-${datalistSeq}`;
      const models = {};
      const modelGrid = h("div", "llm-form-grid");
      modelKeys().forEach((key) => {
        const input = textInput(source && source.modelMap ? source.modelMap[key] : "", `${key} 的實際模型 ID`);
        input.setAttribute("list", datalist.id);
        models[key] = input;
        modelGrid.append(field(`${key[0].toUpperCase()}${key.slice(1)} 對應`, input));
      });
      const modelBox = h("div", "llm-form-group");
      modelBox.append(
        h("span", "llm-form-group-title", "模型對照"),
        modelGrid,
        h("p", "settings-hint", "留空＝沿用原名；填端點上的實際模型 ID"),
        datalist,
      );

      const key = h("input", "modal-input");
      key.type = "password";
      key.autocomplete = "new-password";
      key.spellcheck = false;
      key.placeholder = source && source.keySet ? "已設定（留空表示不變更）" : "貼上金鑰";
      const keyGroup = h("div", "llm-form-group");
      keyGroup.append(field("金鑰", key, "金鑰只保存在伺服器（Windows DPAPI 加密），不會回傳到瀏覽器。"));
      let clearKey = null;
      if (source && source.keySet) {
        const clearWrap = h("label", "llm-check");
        clearKey = h("input");
        clearKey.type = "checkbox";
        clearWrap.append(clearKey, h("span", "", "清除已儲存的金鑰"));
        keyGroup.append(clearWrap);
        clearKey.addEventListener("change", () => {
          key.disabled = clearKey.checked;
          if (clearKey.checked) key.value = "";
        });
      }

      el.append(
        field("名稱", label),
        field("Base URL", baseUrl, "留空＝Anthropic 官方"),
        field("認證方式", authStyle),
        modelBox,
        keyGroup,
      );

      const actions = h("div", "modal-actions llm-form-actions");
      let testButton = null;
      if (source) {
        testButton = button("測試連線");
        testButton.title = "測試的是已儲存的設定";
        testButton.addEventListener("click", () => doTest(source.id));
        actions.append(testButton);
      }
      const cancel = button("取消");
      const save = button("儲存", "primary");
      actions.append(cancel, save);
      el.append(actions);

      state.editor = {
        type: "apiKey",
        mode: source ? "edit" : "create",
        provider,
        id: source ? source.id : null,
        el,
        refs: { label, baseUrl, authStyle, models, datalist, key, clearKey, save, testButton },
      };
      cancel.addEventListener("click", () => closeEditor());
      save.addEventListener("click", () => submitApiEditor());
      el.addEventListener("keydown", (event) => {
        if (event.key === "Enter" && event.target && event.target.tagName === "INPUT" && event.target.type !== "checkbox") {
          event.preventDefault();
          submitApiEditor();
        }
      });

      if (source) {
        view.formSlot.replaceChildren();
      } else {
        view.formSlot.replaceChildren(el);
      }
      fillEditorDatalist();
      refreshEditorButtons();
      renderAll();
      label.focus();
    }

    function fillEditorDatalist() {
      const editor = state.editor;
      if (!editor || editor.type !== "apiKey" || !editor.id) return;
      const models = state.models.get(editor.id) || [];
      editor.refs.datalist.replaceChildren(
        ...models.map((model) => {
          const option = h("option");
          option.value = model;
          return option;
        }),
      );
    }

    function refreshEditorButtons() {
      const editor = state.editor;
      if (!editor || !editor.refs.testButton) return;
      const testing = state.busy.get(editor.id) === "test";
      editor.refs.testButton.disabled = testing;
      editor.refs.testButton.textContent = testing ? "測試中…" : "測試連線";
    }

    async function submitApiEditor() {
      const editor = state.editor;
      if (!editor || editor.type !== "apiKey" || editor.refs.save.disabled) return;
      const refs = editor.refs;
      const label = refs.label.value.trim();
      if (!label) {
        toast("請填寫名稱", "err");
        refs.label.focus();
        return;
      }
      const baseUrl = refs.baseUrl.value.trim();
      if (baseUrl && !/^https?:\/\/\S+$/i.test(baseUrl)) {
        toast("Base URL 需以 http:// 或 https:// 開頭", "err");
        refs.baseUrl.focus();
        return;
      }
      const modelMap = {};
      modelKeys().forEach((key) => {
        const value = refs.models[key].value.trim();
        if (value) modelMap[key] = value;
      });
      const payload = {
        provider: editor.provider,
        kind: "apiKey",
        label,
        baseUrl,
        authStyle: refs.authStyle.value === "bearer" ? "bearer" : "x-api-key",
        modelMap,
      };
      if (editor.id) payload.id = editor.id;
      const keyValue = refs.key.value.trim();
      if (keyValue) payload.apiKey = keyValue;
      else if (refs.clearKey && refs.clearKey.checked) payload.clearKey = true;

      refs.save.disabled = true;
      const response = await call({ kind: "llmSource.upsert", payload });
      if (state.disposed) return;
      refs.save.disabled = false;
      if (!response.ok) {
        toast(friendlyError(response.error, "儲存 API 來源失敗"), "err");
        return;
      }
      refs.key.value = "";
      applyList(response);
      applySource(response.source);
      if (state.editor === editor) closeEditor({ skipRender: true });
      renderAll();
      toast(editor.id ? `已儲存「${label}」` : `已新增「${label}」，可以按「測試連線」確認`, "ok");
    }

    function dispose() {
      if (state.disposed) return;
      state.disposed = true;
      state.pending.forEach((entry) => clearInterval(entry.timer));
      state.pending.clear();
      if (state.editor && state.editor.refs && state.editor.refs.key) state.editor.refs.key.value = "";
    }

    loadList();
    return { section: root, dispose };
  }

  function buildSection(deps) {
    const controller = createController(deps || {});
    controllers.set(controller.section, controller);
    return controller.section;
  }

  function dispose(section) {
    const controller = section ? controllers.get(section) : null;
    if (controller) controller.dispose();
  }

  global.CLItalkLlmSources = {
    buildSection,
    dispose,
    _test: { moveAvailability, rotationStatus, sortSources },
  };
})(typeof window !== "undefined" ? window : this);
