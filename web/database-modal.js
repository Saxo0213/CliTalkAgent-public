(function (global) {
  "use strict";

  let deps = null;

  function enableTabDragging(tabs) {
    let drag = null;
    let suppressClick = false;
    tabs.addEventListener("pointerdown", event => {
      if (event.button !== 0 || event.isPrimary === false ||
          !["mouse", "pen"].includes(event.pointerType)) return;
      suppressClick = false;
      drag = {id:event.pointerId,x:event.clientX,left:tabs.scrollLeft,moved:false};
    });
    tabs.addEventListener("pointermove", event => {
      if (!drag || event.pointerId !== drag.id) return;
      const delta = event.clientX - drag.x;
      if (!drag.moved && Math.abs(delta) < 6) return;
      if (!drag.moved) {
        drag.moved = true;
        tabs.setPointerCapture(drag.id);
        tabs.classList.add("is-dragging");
      }
      event.preventDefault();
      const max = Math.max(0, tabs.scrollWidth - tabs.clientWidth);
      tabs.scrollLeft = Math.max(0, Math.min(max, drag.left - delta));
    });
    const finish = event => {
      if (!drag || event.pointerId !== drag.id) return;
      const previous = drag;
      drag = null;
      suppressClick = previous.moved;
      tabs.classList.remove("is-dragging");
      if (tabs.hasPointerCapture(previous.id)) tabs.releasePointerCapture(previous.id);
    };
    tabs.addEventListener("pointerup", finish);
    tabs.addEventListener("pointercancel", finish);
    tabs.addEventListener("lostpointercapture", finish);
    tabs.addEventListener("dragstart", event => event.preventDefault());
    tabs.addEventListener("click", event => {
      if (!suppressClick || event.detail === 0) return;
      suppressClick = false;
      event.preventDefault();
      event.stopImmediatePropagation();
    }, {capture:true});
  }

  async function openDatabaseModal() {
    const body = document.createElement("div");
    body.className = "settings-stack database-modal-content";
    const loading = document.createElement("p");
    loading.className = "modal-empty";
    loading.textContent = "讀取資料庫狀態中...";
    body.append(loading);
    deps.showModal("資料庫紀錄", body);
    try {
      const response = await deps.command({ kind: "query", resource: "databaseStatus", payload:{metadataOnly:true} });
      if (response.ok === false) throw new Error(response.error || "資料庫讀取失敗");
      renderDatabaseStatus(body, response.data || response);
    } catch (error) {
      loading.textContent = error?.message || "資料庫狀態讀取失敗";
    }
  }

  function renderDatabaseStatus(body, data) {
    body.innerHTML = "";
    const tabs = document.createElement("div");
    tabs.className = "database-tabs";
    enableTabDragging(tabs);
    tabs.title = `${deps.t("db.scopeNote")}\n${deps.t("db.scopeTooltip")}`;
    tabs.setAttribute("aria-label", deps.t("db.scopeNote"));
    tabs.addEventListener("wheel", event => {
      if (event.ctrlKey || event.metaKey || event.deltaX) return;
      const max = Math.max(0, tabs.scrollWidth - tabs.clientWidth);
      const unit = event.deltaMode === 1 ? 16 : event.deltaMode === 2 ? tabs.clientWidth : 1;
      const next = Math.max(0, Math.min(max, tabs.scrollLeft + event.deltaY * unit));
      if (next === tabs.scrollLeft) return;
      tabs.scrollLeft = next;
      event.preventDefault();
    }, {passive:false});
    const panel = document.createElement("section");
    panel.className = "database-table-panel";
    body.append(tabs, panel);

    const tables = databaseTables(data);
    const activate = (tableId) => {
      const table = tables.find((item) => item.id === tableId) || tables[0];
      tabs.querySelectorAll("button").forEach((button) => {
        button.classList.toggle("active", button.dataset.tableId === table.id);
      });
      return renderDatabaseTable(panel, table);
    };
    tables.forEach((table, index) => {
      const button = document.createElement("button");
      button.type = "button";
      button.dataset.tableId = table.id;
      button.textContent = `${table.label || table.id} (${table.total ?? (table.rows || []).length})`;
      button.addEventListener("click", () => activate(table.id));
      tabs.append(button);
      if (index === 0) button.classList.add("active");
    });
    activate(tables[0]?.id || "overview");
  }

  function databaseTables(data) {
    const overviewRows = [];
    (data.categories || []).forEach((category) => {
      (category.metrics || []).forEach((metric) => {
        overviewRows.push({
          category: category.label || category.id,
          item: metric.label || metric.id,
          count: metric.count ?? 0,
        });
      });
    });
    return [
      { id: "overview", label: "總覽", columns: ["category", "item", "count"], rows: overviewRows },
      ...(Array.isArray(data.tables) ? data.tables : []),
    ];
  }

  function compactText(value) {
    const chars = Array.from(String(value ?? "").slice(0, 640).replace(/\s+/g, " ").trim());
    return chars.slice(0,160).join("") + (chars.length > 160 ? "…" : "");
  }

  function createRecordSummary(row, index) {
    const item = document.createElement("article");
    item.className = "database-record";
    const head = document.createElement("div");
    head.className = "database-record-head";
    head.innerHTML = `<strong></strong><time></time>`;
    head.querySelector("strong").textContent = compactText(row.name || row.title || row.nick || row.label || row.item || row.id || row.sessionId || `紀錄 ${index + 1}`);
    const dateColumn = Object.keys(row).find(column => isTimestampColumn(column) && row[column] != null);
    head.querySelector("time").textContent = dateColumn ? databaseCellText(row[dateColumn], dateColumn) : "";
    item.append(head);
    const meta = document.createElement("span");
    meta.className = "database-record-meta";
    meta.textContent = compactText([row.status,row.kind,row.provider,row.scope].filter(Boolean).join(" · "));
    if (meta.textContent) item.append(meta);
    const preview = document.createElement("p");
    preview.className = "database-record-preview";
    preview.textContent = compactText(row.text || row.summary || row.description ||
      (row.count != null ? `${row.category || ""} · ${row.count}` : row.source || row.sessionId || row.childSessionId || ""));
    if (preview.textContent) item.append(preview);
    return item;
  }

  function renderDatabaseTable(panel, table) {
    panel.innerHTML = "";
    const token = {};
    panel._recordToken = token;
    const rows = Array.isArray(table.rows) ? table.rows : [];
    const list = document.createElement("div");
    list.className = "database-record-list";
    const more = document.createElement("button");
    more.type = "button";
    more.className = "database-load-more";
    list.append(more);
    panel.append(list);
    let offset = 0, afterId = null, loading = false, done = false;
    const current = () => panel._recordToken === token && panel.isConnected !== false;
    const loadMore = async () => {
      if (loading || done || !current()) return;
      loading = true;
      more.disabled = true;
      more.textContent = "載入中…";
      try {
        let batch, next;
        if (table.paged) {
          const response = await deps.command({kind:"query",resource:"databaseStatus",payload:{tableId:table.id,offset,afterId,limit:30}});
          if (!current()) return;
          const page = response.data || response;
          if (response.ok === false || page.ok === false || !Array.isArray(page.rows)) {
            throw new Error(response.error || page.error || "資料載入失敗");
          }
          batch = page.rows.slice(0,30);
          next = page.nextOffset;
          if (next != null && (!Number.isFinite(next) || batch.length === 0 ||
              (page.nextAfterId == null && next <= offset))) throw new Error("無效的分頁位置");
          afterId = page.nextAfterId ?? null;
        } else {
          batch = rows.slice(offset,offset+30);
          next = offset + batch.length < rows.length ? offset + batch.length : null;
        }
        batch.forEach((row,index) => list.insertBefore(createRecordSummary(row,offset+index),more));
        if (offset === 0 && batch.length === 0) {
          const empty = document.createElement("p");
          empty.className = "modal-empty";
          empty.textContent = "目前沒有紀錄";
          list.insertBefore(empty,more);
        }
        done = next == null;
        offset = next ?? offset + batch.length;
        more.hidden = done;
        more.textContent = "載入更多";
      } catch (error) {
        if (current()) more.textContent = "載入失敗，點擊重試";
      } finally {
        loading = false;
        more.disabled = false;
      }
    };
    more.addEventListener("click",loadMore);
    list.addEventListener("scroll",() => {
      if (list.scrollHeight - list.scrollTop - list.clientHeight < 160) void loadMore();
    }, {passive:true});
    return loadMore();
  }

  function isTimestampColumn(column) {
    return /(^|_)?(created|updated|completed|archived|timestamp|lastRun|nextRun).*At$|timestampMs/i.test(column || "");
  }

  function databaseCellText(value, column = "") {
    if (value == null) return "";
    if (isTimestampColumn(column) && (typeof value === "number" || /^\d+$/.test(String(value)))) {
      const date = new Date(Number(value));
      if (!Number.isNaN(date.getTime())) return date.toLocaleString();
    }
    if (column === "bytes") return window.CLItalkUtils.formatBytes(value);
    if (typeof value === "object") return JSON.stringify(value);
    return String(value);
  }

  function open(ctx) {
    deps = ctx;
    return openDatabaseModal();
  }

  global.CLItalkDatabaseModal = {
    open,
  };
})(typeof window !== "undefined" ? window : this);
