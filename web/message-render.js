(function (global) {
  "use strict";

  // 渲染助理卡內文：markdown 引擎加 pipe-table 偵測。
  function renderMessageBody(container, text) {
    const md = window.CLItalkMarkdown;
    const source = text || "";
    const table = parseMarkdownTable(source);
    if (!table) {
      if (md) {
        container.innerHTML = md.render(source);
      } else {
        container.textContent = source;
      }
      wireWebArtifacts(container);
      wireCodeCopy(container);
      wireCodeCollapse(container);
      return;
    }
    if (table.before.trim()) {
      if (md) {
        const wrap = document.createElement("div");
        wrap.innerHTML = md.render(table.before.trim());
        while (wrap.firstChild) container.append(wrap.firstChild);
      } else {
        const p = document.createElement("p");
        p.textContent = table.before.trim();
        container.append(p);
      }
    }
    container.append(renderTable(table.headers, table.rows));
    if (table.after.trim()) {
      if (md) {
        const wrap = document.createElement("div");
        wrap.innerHTML = md.render(table.after.trim());
        while (wrap.firstChild) container.append(wrap.firstChild);
      } else {
        const p = document.createElement("p");
        p.textContent = table.after.trim();
        container.append(p);
      }
    }
    wireWebArtifacts(container);
    wireCodeCopy(container);
    wireCodeCollapse(container);
  }

  function wireWebArtifacts(scope) {
    const blocks = scope.querySelectorAll('pre[data-lang="clitalk-table"]');
    blocks.forEach((pre) => {
      const code = pre.querySelector("code");
      if (!code) return;
      const table = buildStructuredTable(code.textContent || "");
      if (table && pre.parentNode) pre.parentNode.replaceChild(table, pre);
    });
  }

  function buildStructuredTable(raw) {
    let data;
    try {
      data = JSON.parse(raw);
    } catch (err) {
      return null;
    }
    if (!data || typeof data !== "object") return null;
    const columns = normalizeTableColumns(data.columns);
    const rows = Array.isArray(data.rows) ? data.rows : [];
    if (!columns.length || !rows.length) return null;

    const wrap = document.createElement("div");
    wrap.className = "web-table";
    if (typeof data.title === "string" && data.title.trim()) {
      const title = document.createElement("div");
      title.className = "web-table-title";
      title.textContent = data.title.trim();
      wrap.append(title);
    }

    const scroller = document.createElement("div");
    scroller.className = "web-table-scroll";
    const table = document.createElement("table");
    const thead = document.createElement("thead");
    const headRow = document.createElement("tr");
    columns.forEach((column) => {
      const th = document.createElement("th");
      th.textContent = column.label;
      if (column.align) th.className = `align-${column.align}`;
      headRow.append(th);
    });
    thead.append(headRow);
    table.append(thead);

    const tbody = document.createElement("tbody");
    rows.forEach((row) => {
      if (!row || typeof row !== "object") return;
      const tr = document.createElement("tr");
      if (typeof row._tone === "string") tr.className = `tone-${row._tone}`;
      columns.forEach((column) => {
        const td = document.createElement("td");
        if (column.align) td.className = `align-${column.align}`;
        const value = row[column.key];
        td.textContent = value == null ? "" : String(value);
        tr.append(td);
      });
      tbody.append(tr);
    });
    table.append(tbody);
    scroller.append(table);
    wrap.append(scroller);

    if (typeof data.caption === "string" && data.caption.trim()) {
      const caption = document.createElement("div");
      caption.className = "web-table-caption";
      caption.textContent = data.caption.trim();
      wrap.append(caption);
    }
    return wrap;
  }

  function normalizeTableColumns(columns) {
    if (!Array.isArray(columns)) return [];
    return columns
      .map((column) => {
        if (typeof column === "string" && column.trim()) {
          return { key: column.trim(), label: column.trim(), align: "" };
        }
        if (!column || typeof column !== "object") return null;
        const key = typeof column.key === "string" ? column.key.trim() : "";
        if (!key) return null;
        const label = typeof column.label === "string" && column.label.trim() ? column.label.trim() : key;
        const align = column.align === "right" || column.align === "center" ? column.align : "";
        return { key, label, align };
      })
      .filter(Boolean);
  }

  /** 為程式碼區塊的「複製」鈕掛事件。 */
  function wireCodeCopy(scope) {
    const btns = scope.querySelectorAll(".code-copy");
    btns.forEach((btn) => {
      btn.addEventListener("click", (e) => {
        e.stopPropagation();
        const pre = btn.closest("pre");
        const code = pre ? pre.querySelector("code") : null;
        if (!code) return;
        const text = code.textContent;
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(text);
        } else {
          const ta = document.createElement("textarea");
          ta.value = text;
          document.body.appendChild(ta);
          ta.select();
          try {
            document.execCommand("copy");
          } catch (err) {
          }
          document.body.removeChild(ta);
        }
        const old = btn.textContent;
        btn.textContent = "已複製";
        setTimeout(() => {
          btn.textContent = old;
        }, 1400);
      });
    });
  }

  /**
   * 把程式碼區塊改造成可收合的框：超過 COLLAPSE_THRESHOLD 行預設收合，
   * 點標頭展開／收合；較短的片段直接攤開。收合狀態只存在 DOM class。
   */
  function wireCodeCollapse(scope) {
    const COLLAPSE_THRESHOLD = 3;
    const pres = scope.querySelectorAll("pre");
    pres.forEach((pre) => {
      let lines = parseInt(pre.getAttribute("data-lines"), 10);
      if (isNaN(lines)) {
        const codeEl = pre.querySelector("code");
        lines = codeEl ? codeEl.textContent.split("\n").length : 0;
      }
      const lang = (pre.getAttribute("data-lang") || "").trim();

      const head = pre.querySelector(".code-head");
      if (!head) return;

      const label = "程式碼 · " + (lang ? lang + " · " : "") + lines + " 行";

      const langSpan = head.querySelector(".code-lang");
      const caret = document.createElement("span");
      caret.className = "code-caret";
      caret.textContent = "▸";
      const summary = document.createElement("span");
      summary.className = "code-summary";
      summary.textContent = label;
      if (langSpan) {
        head.insertBefore(caret, langSpan);
        head.insertBefore(summary, langSpan);
        head.removeChild(langSpan);
      } else {
        head.insertBefore(summary, head.firstChild);
        head.insertBefore(caret, summary);
      }

      if (lines <= COLLAPSE_THRESHOLD) {
        pre.classList.add("code-tiny");
        return;
      }

      pre.classList.add("code-collapsible", "collapsed");
      head.addEventListener("click", (e) => {
        if (e.target.closest(".code-copy")) return;
        const collapsed = pre.classList.toggle("collapsed");
        caret.textContent = collapsed ? "▸" : "▾";
      });
    });
  }

  function parseMarkdownTable(text) {
    const lines = text.split(/\r?\n/);
    for (let i = 0; i < lines.length - 1; i += 1) {
      if (!isTableRow(lines[i]) || !isSeparatorRow(lines[i + 1])) continue;
      const headers = splitTableRow(lines[i]);
      const rows = [];
      let end = i + 2;
      while (end < lines.length && isTableRow(lines[end])) {
        rows.push(splitTableRow(lines[end]));
        end += 1;
      }
      if (!headers.length || !rows.length) continue;
      return { before: lines.slice(0, i).join("\n"), headers, rows, after: lines.slice(end).join("\n") };
    }
    return null;
  }

  function isTableRow(line) {
    return /^\s*\|.+\|\s*$/.test(line);
  }

  function isSeparatorRow(line) {
    return /^\s*\|?[\s:-]+\|[\s|:-]*$/.test(line) && line.includes("---");
  }

  function splitTableRow(line) {
    return line.trim().replace(/^\|/, "").replace(/\|$/, "").split("|").map((cell) => cell.trim());
  }

  function renderTable(headers, rows) {
    const wrap = document.createElement("div");
    wrap.className = "table-wrap";
    const table = document.createElement("table");
    const thead = document.createElement("thead");
    const headRow = document.createElement("tr");
    headers.forEach((header) => {
      const th = document.createElement("th");
      th.textContent = header;
      headRow.append(th);
    });
    thead.append(headRow);
    table.append(thead);
    const tbody = document.createElement("tbody");
    rows.forEach((row) => {
      const tr = document.createElement("tr");
      headers.forEach((_, index) => {
        const td = document.createElement("td");
        td.textContent = row[index] || "";
        tr.append(td);
      });
      tbody.append(tr);
    });
    table.append(tbody);
    wrap.append(table);
    return wrap;
  }

  global.CLItalkMessageRender = {
    renderMessageBody,
    wireWebArtifacts,
    buildStructuredTable,
    normalizeTableColumns,
    wireCodeCopy,
    wireCodeCollapse,
    parseMarkdownTable,
    isTableRow,
    isSeparatorRow,
    splitTableRow,
    renderTable,
  };
})(typeof window !== "undefined" ? window : this);
