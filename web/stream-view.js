(function (global) {
  "use strict";

  var MEMORY_FENCE_OPEN = "<memory-context>";
  var MEMORY_FENCE_CLOSE = "</memory-context>";
  var MEMORY_NUDGE_OPEN = "<memory-nudge>";
  var MEMORY_NUDGE_CLOSE = "</memory-nudge>";
  var INTERNAL_TURN_OPEN = "<internal-turn>";
  var INTERNAL_TURN_CLOSE = "</internal-turn>";
  var SYSTEM_UPDATES_OPEN = "<system-updates>";
  var SYSTEM_UPDATES_CLOSE = "</system-updates>";
  var TOOL_PROGRESS_OPEN = "<tool-progress-token>";
  var TOOL_PROGRESS_CLOSE = "</tool-progress-token>";

  var RECONNECT_BASE_MS = 1000;
  var RECONNECT_MAX_MS = 10000;

  var STREAM_REPLAY_SETTLE_MS = 140;
  var STREAM_REPLAY_HARD_MS = 800;

  var ATTACHMENT_PROMPT_MARKER = "\n---\nAttachments:";
  var SERVER_DEFAULT_ATTACHMENT_TEXT = "請查看附件。";
  var ECHO_DEDUP_TTL_MS = 30000;

  /** 剝掉附件後綴；找不到 marker 則原樣回傳。 */
  function stripAttachmentSuffix(text) {
    if (typeof text !== "string") return "";
    var idx = text.indexOf(ATTACHMENT_PROMPT_MARKER);
    if (idx === -1) return text;
    return text.slice(0, idx).replace(/\s+$/, "");
  }

  /** 剝掉一種 fence 的所有成對區塊（含標記）；不成對則原樣保留。 */
  function stripFencedBlock(message, openTag, closeTag) {
    var out = "";
    var rest = message;
    for (;;) {
      var open = rest.indexOf(openTag);
      if (open === -1) {
        out += rest;
        break;
      }
      var closeRel = rest.indexOf(closeTag, open);
      if (closeRel === -1) {
        out += rest;
        break;
      }
      out += rest.slice(0, open);
      rest = rest.slice(closeRel + closeTag.length).replace(/^\s+/, "");
    }
    return out.trim();
  }

  /** 去掉系統注入的 fence 區塊，只留使用者訊息；找不到 fence 則原樣回傳。 */
  function stripMemoryFence(message) {
    if (typeof message !== "string") return message == null ? "" : String(message);
    var out = stripFencedBlock(message, MEMORY_FENCE_OPEN, MEMORY_FENCE_CLOSE);
    out = stripFencedBlock(out, MEMORY_NUDGE_OPEN, MEMORY_NUDGE_CLOSE);
    out = stripFencedBlock(out, INTERNAL_TURN_OPEN, INTERNAL_TURN_CLOSE);
    out = stripFencedBlock(out, SYSTEM_UPDATES_OPEN, SYSTEM_UPDATES_CLOSE);
    out = stripFencedBlock(out, TOOL_PROGRESS_OPEN, TOOL_PROGRESS_CLOSE);
    return out;
  }

  /** 安全解析 JSON；失敗回 null（不丟例外）。 */
  function parseJson(text) {
    try {
      return JSON.parse(text);
    } catch (e) {
      return null;
    }
  }

  /** 把工具 input 壓成一行簡短摘要。 */
  function summarizeToolInput(input) {
    if (input == null) return "";
    if (typeof input === "string") return truncate(input, 120);
    if (typeof input !== "object") return truncate(String(input), 120);
    var parts = [];
    var keys = Object.keys(input);
    for (var i = 0; i < keys.length && parts.length < 4; i += 1) {
      var key = keys[i];
      var value = input[key];
      var rendered;
      if (value == null) {
        rendered = "null";
      } else if (typeof value === "string") {
        rendered = truncate(value.replace(/\s+/g, " "), 60);
      } else if (typeof value === "object") {
        try {
          rendered = truncate(JSON.stringify(value), 60);
        } catch (e) {
          rendered = "[object]";
        }
      } else {
        rendered = String(value);
      }
      parts.push(key + ": " + rendered);
    }
    return truncate(parts.join("  ·  "), 160);
  }

  function truncate(text, max) {
    if (typeof text !== "string") return text;
    if (text.length <= max) return text;
    return text.slice(0, Math.max(0, max - 1)) + "…";
  }

  /** 從 tool_result 事件抽出可顯示的文字（content 可為字串或區塊陣列）。 */
  function toolResultText(value) {
    var content =
      (value &&
        value.message &&
        value.message.content) ||
      (value && value.content) ||
      (value && value.result);
    if (content == null) return "";
    if (typeof content === "string") return content;
    if (Array.isArray(content)) {
      var chunks = [];
      for (var i = 0; i < content.length; i += 1) {
        var block = content[i];
        if (typeof block === "string") {
          chunks.push(block);
        } else if (block && typeof block === "object") {
          if (typeof block.text === "string") {
            chunks.push(block.text);
          } else if (typeof block.content === "string") {
            chunks.push(block.content);
          } else if (Array.isArray(block.content)) {
            for (var j = 0; j < block.content.length; j += 1) {
              var inner = block.content[j];
              if (inner && typeof inner.text === "string") chunks.push(inner.text);
            }
          }
        }
      }
      return chunks.join("");
    }
    try {
      return JSON.stringify(content);
    } catch (e) {
      return "";
    }
  }

  /** HTML escape。 */
  function escapeHtml(text) {
    return String(text == null ? "" : text).replace(/[&<>"']/g, function (c) {
      return c === "&"
        ? "&amp;"
        : c === "<"
          ? "&lt;"
          : c === ">"
            ? "&gt;"
            : c === '"'
              ? "&quot;"
              : "&#39;";
    });
  }

  /** 逐字轉義 regex 特殊字元。 */
  function escapeRegExp(text) {
    return String(text).replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  }

  /** escape 後把 needle 以純文字子字串逐一包上 <mark>；needle 為空則只回傳 escape 後的文字。 */
  function highlightLiteral(text, needle) {
    var escaped = escapeHtml(text);
    if (!needle) return escaped;
    var escNeedle = escapeHtml(needle);
    if (!escNeedle) return escaped;
    var rx = new RegExp(escapeRegExp(escNeedle), "gi");
    return escaped.replace(rx, function (m) {
      return '<mark class="stream-tool-mark">' + m + "</mark>";
    });
  }

  /** 建立 stream 視圖。mount 為掛載容器；opts.token / opts.locale。 */
  function create(mount, opts) {
    opts = opts || {};
    var token = opts.token || "";

    mount.innerHTML = "";
    var root = document.createElement("div");
    root.className = "stream-view";

    var statusBar = document.createElement("div");
    statusBar.className = "stream-status";
    var statusChip = document.createElement("span");
    statusChip.className = "stream-chip stream-chip-idle";
    statusChip.textContent = "idle";
    statusBar.appendChild(statusChip);
    var modelLabel = document.createElement("span");
    modelLabel.className = "stream-model";
    statusBar.appendChild(modelLabel);

    var log = document.createElement("div");
    log.className = "stream-log";

    var jumpBtn = document.createElement("button");
    jumpBtn.type = "button";
    jumpBtn.className = "stream-jump-latest";
    jumpBtn.hidden = true;
    jumpBtn.textContent = "回到底部 ↓";
    jumpBtn.addEventListener("click", function (event) {
      event.preventDefault();
      log.scrollTop = log.scrollHeight;
      updateJumpBtn();
    });

    root.appendChild(statusBar);
    root.appendChild(log);
    root.appendChild(jumpBtn);
    mount.appendChild(root);

    var ws = null;
    var currentSessionId = null;
    var currentProvider = "claude";
    var transcriptOnly = false;
    var reconnectTimer = null;
    var reconnectAttempt = 0;

    var nodeRegistry = {};
    var toolIndex = {};
    var turnIndex = {};
    var pendingToolQueue = [];
    var currentTurn = null;
    var currentLiveTextNode = null;
    var turnSeqCounter = 0;
    var currentReadGroup = null;

    var replaying = false;
    var replaySettleTimer = null;
    var replayHardTimer = null;
    var renderedTurnCount = 0;
    var transcriptSnapshot = [];
    var pendingEcho = null;
    var pendingTranscript = null;

    function setStatus(label, kind) {
      statusChip.textContent = label;
      statusChip.className = "stream-chip stream-chip-" + (kind || "idle");
    }

    function atBottom() {
      return log.scrollHeight - log.scrollTop - log.clientHeight < 40;
    }

    // 依是否捲離底且非回放中，切換回底鈕顯示。
    function updateJumpBtn() {
      var away = log.scrollHeight - log.scrollTop - log.clientHeight >= 40;
      if (away && !replaying) {
        jumpBtn.hidden = false;
        jumpBtn.classList.add("is-visible");
      } else {
        jumpBtn.classList.remove("is-visible");
        jumpBtn.hidden = true;
      }
    }
    log.addEventListener("scroll", updateJumpBtn);

    function scrollToBottomIfNeeded(wasAtBottom) {
      if (wasAtBottom) log.scrollTop = log.scrollHeight;
      updateJumpBtn();
    }

    // 開始隱形回放：事件照常 append，靜下來後才 pin 到底並顯示。
    function beginReplay() {
      if (replaySettleTimer) {
        clearTimeout(replaySettleTimer);
        replaySettleTimer = null;
      }
      if (replayHardTimer) {
        clearTimeout(replayHardTimer);
        replayHardTimer = null;
      }
      replaying = true;
      root.classList.add("stream-replaying");
      updateJumpBtn();
      scheduleReplaySettle();
    }

    function scheduleReplaySettle() {
      if (!replaying) return;
      if (replaySettleTimer) clearTimeout(replaySettleTimer);
      replaySettleTimer = setTimeout(finishReplay, STREAM_REPLAY_SETTLE_MS);
      if (!replayHardTimer) {
        replayHardTimer = setTimeout(finishReplay, STREAM_REPLAY_HARD_MS);
      }
    }

    function finishReplay() {
      if (replaySettleTimer) {
        clearTimeout(replaySettleTimer);
        replaySettleTimer = null;
      }
      if (replayHardTimer) {
        clearTimeout(replayHardTimer);
        replayHardTimer = null;
      }
      if (!replaying) return;
      replaying = false;
      log.scrollTop = log.scrollHeight;
      root.classList.remove("stream-replaying");
      updateJumpBtn();
      if (pendingTranscript) {
        var deferred = pendingTranscript;
        pendingTranscript = null;
        renderTranscriptNow(deferred);
      }
    }

    // 新建一個 turn；role 為 user/assistant/system。
    function newTurn(role) {
      var prefix = role === "user" ? "u" : role === "assistant" ? "a" : "s";
      turnSeqCounter += 1;
      var turn = {
        turnId: prefix + "-" + turnSeqCounter,
        role: role,
        parts: [],
        seqByKind: {},
        textPart: null,
      };
      turnIndex[turn.turnId] = turn;
      currentTurn = turn;
      currentReadGroup = null;
      return turn;
    }

    // 取得目前 assistant turn，必要時新建。
    function ensureAssistantTurn() {
      if (currentTurn && currentTurn.role === "assistant") return currentTurn;
      return newTurn("assistant");
    }

    // 產生決定性 partId（turnId:kind:seq）。
    function nextPartId(turn, kind) {
      var seq = turn.seqByKind[kind] || 0;
      turn.seqByKind[kind] = seq + 1;
      return turn.turnId + ":" + kind + ":" + seq;
    }

    // 已註冊的 part 就地更新，否則建立節點、掛載並註冊；依貼底狀態跟隨捲動。
    function upsertPart(turn, part) {
      var existing = nodeRegistry[part.partId];
      if (existing) {
        var wasAtBottom = atBottom();
        updateNodeForPart(existing, part);
        scrollToBottomIfNeeded(wasAtBottom);
        return existing;
      }
      if (
        part.kind === "tool" &&
        part.tool &&
        isReadTool(((part.tool.name) || "").toLowerCase())
      ) {
        return createReadSlot(turn, part);
      }
      currentReadGroup = null;
      var node = createNodeForPart(part);
      node.setAttribute("data-part-id", part.partId);
      node._part = part;
      nodeRegistry[part.partId] = node;
      if (part.kind === "tool" && part.tool) {
        if (part.tool.id) toolIndex[part.tool.id] = part.partId;
        if (part.tool.status === "pending") pendingToolQueue.push(part.partId);
      }
      if (part.kind === "text" && part.state === "live") currentLiveTextNode = node;
      mountNode(turn, node);
      return node;
    }

    // 把節點掛進 .stream-log 並依貼底狀態跟隨捲動。
    function mountNode(turn, node) {
      var wasAtBottom = atBottom();
      log.appendChild(node);
      scrollToBottomIfNeeded(wasAtBottom);
    }

    function createNodeForPart(part) {
      if (part.kind === "text") return createTextNode(part);
      if (part.kind === "tool") return createToolNode(part);
      if (part.kind === "image") return createImageNode(part);
      return createNoticeNode(part);
    }

    function updateNodeForPart(node, part) {
      node._part = part;
      if (node._group) {
        updateReadSlot(node, part);
        return;
      }
      if (part.kind === "text") updateTextNode(node, part);
      else if (part.kind === "tool") updateToolNode(node, part);
      else if (part.kind === "notice") updateNoticeNode(node, part);
    }

    // 以 message-render 把文字渲染成 markdown；模組缺失或出錯時退回純文字。
    function applyMarkdown(el, text) {
      if (!el) return;
      var mr = global.CLItalkMessageRender;
      if (mr && typeof mr.renderMessageBody === "function") {
        try {
          el.innerHTML = "";
          el.classList.add("md");
          mr.renderMessageBody(el, text || "");
          return;
        } catch (e) {
        }
      }
      el.textContent = text || "";
    }

    // 找未閉合的 ``` fenced block，回傳 { before, lang } 或 null。
    function findOpenFence(text) {
      var lines = String(text || "").split("\n");
      var inCode = false;
      var startIdx = -1;
      var startLang = "";
      for (var i = 0; i < lines.length; i++) {
        var m = lines[i].match(/^```\s*([\w+-]*)\s*$/);
        if (m) {
          if (inCode) {
            inCode = false;
          } else {
            inCode = true;
            startIdx = i;
            startLang = m[1] || "";
          }
        }
      }
      if (!inCode) return null;
      return { before: lines.slice(0, startIdx).join("\n"), lang: startLang };
    }

    // 串流中顯示 assistant 原文；有未閉合 ``` 時以「Generating <lang>…」佔位。
    function renderLiveText(node, text) {
      var el = node._textEl;
      if (!el) return;
      var open = findOpenFence(text);
      if (!open) {
        el.textContent = text || "";
        return;
      }
      el.textContent = open.before ? open.before + "\n" : "";
      var ph = document.createElement("span");
      ph.className = "stream-code-generating";
      ph.textContent = "Generating " + (open.lang || "code") + "…";
      el.appendChild(ph);
    }

    function createTextNode(part) {
      var line = document.createElement("div");
      line.className = "stream-line stream-line-" + (part.role === "user" ? "user" : "assistant");
      line.setAttribute("data-state", part.state === "done" ? "done" : "live");
      var tag = document.createElement("span");
      tag.className = "stream-role-tag";
      tag.textContent = part.role === "user" ? "你" :
        (part.provider || currentProvider) === "codex" ? "Codex" : "Claude";
      line.appendChild(tag);
      var span = document.createElement("span");
      span.className = "stream-text";
      if (part.role === "assistant" && part.state === "done") {
        applyMarkdown(span, part.text || "");
      } else {
        span.textContent = part.text || "";
      }
      line.appendChild(span);
      line._textEl = span;
      return line;
    }

    function updateTextNode(node, part) {
      if (node.getAttribute("data-state") === "done") return;
      if (part.role === "assistant") renderLiveText(node, part.text || "");
      else if (node._textEl) node._textEl.textContent = part.text || "";
    }

    // 依 part.tool.status 設定卡片的 data-state（pending/ok/error）。
    function setToolCardState(card, part) {
      var status = (part.tool && part.tool.status) || "pending";
      card.setAttribute(
        "data-state",
        status === "ok" ? "ok" : status === "error" ? "error" : "pending",
      );
    }

    // 標題列一行摘要：優先用 tool.detail，否則把 tool.input 壓成一行。
    function toolTitleSummary(part) {
      if (part.tool && typeof part.tool.detail === "string" && part.tool.detail !== "") {
        return part.tool.detail;
      }
      return summarizeToolInput(part.tool && part.tool.input);
    }

    // 展開區的 input 明細（pretty JSON 或 detail 字串）；與標題相同時回傳空字串。
    function toolInputDetail(part, titleSummary) {
      var text = "";
      if (part.tool && part.tool.input != null) {
        try {
          text = truncate(JSON.stringify(part.tool.input, null, 2), 1200);
        } catch (e) {
          text = "";
        }
      }
      if (!text && part.tool && typeof part.tool.detail === "string") {
        text = part.tool.detail;
      }
      if (text && titleSummary != null && text === titleSummary) return "";
      return text;
    }

    // 以程式改變折疊狀態並打旗標，讓 toggle 監聽器分辨非使用者操作。
    function setCardOpen(card, open) {
      if (card.open === open) return;
      card._programmatic = true;
      card.open = open;
    }

    function createToolNode(part) {
      var card = document.createElement("details");
      card.className = "stream-tool-card";
      setToolCardState(card, part);

      card.addEventListener("toggle", function () {
        if (card._programmatic) {
          card._programmatic = false;
          return;
        }
        card._userToggled = true;
      });

      var summary = document.createElement("summary");
      summary.className = "stream-tool-summary";
      var dot = document.createElement("span");
      dot.className = "stream-tool-dot";
      summary.appendChild(dot);
      var nameEl = document.createElement("span");
      nameEl.className = "stream-tool-name";
      nameEl.textContent = "⚙ " + ((part.tool && part.tool.name) || "tool");
      summary.appendChild(nameEl);
      var titleEl = document.createElement("span");
      titleEl.className = "stream-tool-title";
      var titleSummary = toolTitleSummary(part);
      titleEl.textContent = titleSummary;
      summary.appendChild(titleEl);
      var chev = document.createElement("span");
      chev.className = "stream-tool-chevron";
      chev.textContent = "›";
      summary.appendChild(chev);
      card.appendChild(summary);

      var detail = document.createElement("div");
      detail.className = "stream-tool-detail";
      card.appendChild(detail);
      card._titleEl = titleEl;
      card._detailEl = detail;

      var inputText = toolInputDetail(part, titleSummary);
      if (inputText) {
        var inp = document.createElement("div");
        inp.className = "stream-tool-input";
        inp.textContent = inputText;
        detail.appendChild(inp);
        card._inputEl = inp;
      }
      writeToolResultBody(card, part);

      if (part.tool && part.tool.status === "error") setCardOpen(card, true);
      return card;
    }

    function isGrepTool(name) {
      return name.indexOf("grep") !== -1 || name.indexOf("ripgrep") !== -1;
    }
    function isBashTool(name) {
      return name === "bash" || name.indexOf("bash") !== -1 || name.indexOf("shell") !== -1;
    }
    function grepPattern(part) {
      var input = part.tool && part.tool.input;
      if (!input || typeof input !== "object") return "";
      return input.pattern || input.query || input.regexp || input.search || "";
    }

    // grep / search：對 pattern 做逐字高亮。
    function renderGrepResult(body, text, part) {
      var pattern = grepPattern(part);
      body.innerHTML = highlightLiteral(text, pattern);
    }
    function renderBashResult(body, text) {
      body.textContent = text;
    }
    function renderGenericResult(body, text) {
      body.textContent = text;
    }

    // 把工具結果寫進同一張卡的展開區（沒有就建、有就更新），依工具名選 renderer。
    function writeToolResultBody(card, part) {
      var result = part.tool && part.tool.result;
      if (result == null || result === "") return;
      var body = card._resultEl;
      if (!body) {
        body = document.createElement("div");
        body.className = "stream-tool-result-body";
        (card._detailEl || card).appendChild(body);
        card._resultEl = body;
      }
      var text = truncate(String(result).replace(/\s+$/g, ""), 600);
      var name = ((part.tool && part.tool.name) || "").toLowerCase();
      if (isGrepTool(name)) renderGrepResult(body, text, part);
      else if (isBashTool(name)) renderBashResult(body, text);
      else renderGenericResult(body, text);
    }

    function updateToolNode(card, part) {
      var prevState = card.getAttribute("data-state");
      setToolCardState(card, part);
      var titleSummary = toolTitleSummary(part);
      if (card._titleEl) card._titleEl.textContent = titleSummary;
      var inputText = toolInputDetail(part, titleSummary);
      if (inputText) {
        if (!card._inputEl) {
          var inp = document.createElement("div");
          inp.className = "stream-tool-input";
          var detail = card._detailEl || card;
          detail.insertBefore(inp, detail.firstChild);
          card._inputEl = inp;
        }
        card._inputEl.textContent = inputText;
      }
      writeToolResultBody(card, part);
      var newState = card.getAttribute("data-state");
      if (newState === "error" && prevState !== "error" && !card._userToggled) {
        setCardOpen(card, true);
      }
    }

    // 判斷是否為讀檔類工具（相鄰的讀檔工具會聚合成一張卡）。
    function isReadTool(name) {
      if (!name) return false;
      if (name.indexOf("read") === 0) return true;
      return name === "cat" || name === "view" || name === "notebookread" || name === "notebook_read";
    }

    // 從讀檔工具的 input 或 detail 取出檔案路徑。
    function readFilePath(part) {
      var input = part.tool && part.tool.input;
      if (input && typeof input === "object") {
        var p =
          input.file_path ||
          input.path ||
          input.file ||
          input.target_file ||
          input.notebook_path;
        if (p) return String(p);
      }
      var d = part.tool && part.tool.detail;
      if (typeof d === "string" && d) {
        var m = d.match(/(?:file_path|path|file)\s*[:=]\s*(\S+)/i);
        if (m) return m[1];
        return d;
      }
      return "";
    }

    function baseName(p) {
      if (!p) return "";
      var s = String(p).replace(/[\\/]+$/, "");
      var idx = Math.max(s.lastIndexOf("/"), s.lastIndexOf("\\"));
      return idx >= 0 ? s.slice(idx + 1) : s;
    }

    function readSlotLabel(part) {
      return readFilePath(part) || (part.tool && part.tool.name) || "file";
    }

    // 開一張新的讀檔聚合卡。
    function createReadGroup(turn, part) {
      var card = document.createElement("details");
      card.className = "stream-tool-card stream-read-group";
      card.setAttribute("data-state", "pending");
      card.addEventListener("toggle", function () {
        if (card._programmatic) {
          card._programmatic = false;
          return;
        }
        card._userToggled = true;
      });
      var summary = document.createElement("summary");
      summary.className = "stream-tool-summary";
      var dot = document.createElement("span");
      dot.className = "stream-tool-dot";
      summary.appendChild(dot);
      var nameEl = document.createElement("span");
      nameEl.className = "stream-tool-name";
      nameEl.textContent = "📄 Read";
      summary.appendChild(nameEl);
      var titleEl = document.createElement("span");
      titleEl.className = "stream-tool-title";
      summary.appendChild(titleEl);
      var chev = document.createElement("span");
      chev.className = "stream-tool-chevron";
      chev.textContent = "›";
      summary.appendChild(chev);
      card.appendChild(summary);
      var list = document.createElement("div");
      list.className = "stream-tool-detail stream-read-list";
      card.appendChild(list);
      var group = { turnId: turn.turnId, card: card, listEl: list, titleEl: titleEl, members: [] };
      mountNode(turn, card);
      return group;
    }

    // 建一個讀檔 slot；併入當前開放組，跨 turn 或沒有開放組就先開新聚合卡。
    function createReadSlot(turn, part) {
      var group = currentReadGroup;
      if (!group || group.turnId !== turn.turnId) {
        group = createReadGroup(turn, part);
        currentReadGroup = group;
      }
      var slot = document.createElement("div");
      slot.className = "stream-read-file";
      slot.setAttribute("data-part-id", part.partId);
      slot._part = part;
      slot._group = group;
      var nameEl = document.createElement("div");
      nameEl.className = "stream-read-file-name";
      nameEl.textContent = readSlotLabel(part);
      slot.appendChild(nameEl);
      slot._nameEl = nameEl;
      applyReadSlotState(slot, part);
      group.listEl.appendChild(slot);
      nodeRegistry[part.partId] = slot;
      if (part.tool.id) toolIndex[part.tool.id] = part.partId;
      if (part.tool.status === "pending") pendingToolQueue.push(part.partId);
      group.members.push(part);
      writeToolResultBody(slot, part);
      refreshReadGroup(group);
      if (part.tool.status === "error" && !group.card._userToggled) setCardOpen(group.card, true);
      var wasAtBottom = atBottom();
      scrollToBottomIfNeeded(wasAtBottom);
      return slot;
    }

    function applyReadSlotState(slot, part) {
      var status = (part.tool && part.tool.status) || "pending";
      slot.setAttribute(
        "data-state",
        status === "ok" ? "ok" : status === "error" ? "error" : "pending",
      );
    }

    // 更新聚合卡內某個檔案 slot 的檔名、狀態與結果，並刷新聚合標題與狀態。
    function updateReadSlot(slot, part) {
      slot._part = part;
      if (slot._nameEl) slot._nameEl.textContent = readSlotLabel(part);
      applyReadSlotState(slot, part);
      writeToolResultBody(slot, part);
      var group = slot._group;
      if (group) {
        refreshReadGroup(group);
        if (part.tool && part.tool.status === "error" && !group.card._userToggled) {
          setCardOpen(group.card, true);
        }
      }
    }

    // 依成員重算聚合卡標題與狀態；單檔顯示檔名，多檔顯示「N files · 預覽」。
    function refreshReadGroup(group) {
      var members = group.members;
      var n = members.length;
      var names = [];
      var anyError = false;
      var anyPending = false;
      for (var i = 0; i < members.length; i++) {
        var st = members[i].tool && members[i].tool.status;
        if (st === "error") anyError = true;
        else if (st !== "ok") anyPending = true;
        names.push(baseName(readFilePath(members[i])) || (members[i].tool && members[i].tool.name) || "file");
      }
      group.card.setAttribute("data-state", anyError ? "error" : anyPending ? "pending" : "ok");
      var title;
      if (n <= 1) {
        title = names[0] || "";
      } else {
        var previewMax = 4;
        var preview = names.slice(0, previewMax).join(", ");
        var more = n - previewMax;
        if (more > 0) preview += " …+" + more + " more";
        title = n + " files · " + preview;
      }
      group.titleEl.textContent = title;
    }

    function createImageNode(part) {
      var line = document.createElement("div");
      line.className = "stream-line stream-line-user";
      var grid = document.createElement("div");
      grid.className = "stream-image-grid";
      var images = part.images || [];
      for (var i = 0; i < images.length; i++) {
        var imgObj = images[i];
        if (!imgObj || !imgObj.dataUrl) continue;
        var img = document.createElement("img");
        img.className = "stream-image-thumb";
        img.src = imgObj.dataUrl;
        img.alt = imgObj.name || "image";
        grid.appendChild(img);
      }
      line.appendChild(grid);
      return line;
    }

    function createNoticeNode(part) {
      var card = document.createElement("div");
      card.className = "stream-card stream-card-" + (part.noticeRole || "system");
      var badge = document.createElement("span");
      badge.className = "stream-badge stream-badge-" + (part.noticeRole || "system");
      badge.textContent = part.label || "";
      card.appendChild(badge);
      if (part.body != null && part.body !== "") {
        var bodyEl = document.createElement("span");
        bodyEl.className = "stream-card-body";
        bodyEl.textContent = part.body;
        card.appendChild(bodyEl);
      }
      card._badge = badge;
      return card;
    }

    function updateNoticeNode(node, part) {
      if (node._badge) node._badge.textContent = part.label || "";
    }

    // 加一張 notice 卡；附到目前 turn，沒有則開一個 system turn。
    function addNotice(noticeRole, label, body) {
      var turn = currentTurn || newTurn("system");
      var pid = nextPartId(turn, "notice");
      var part = {
        partId: pid,
        kind: "notice",
        state: "done",
        noticeRole: noticeRole,
        label: label,
        body: body,
      };
      turn.parts.push(part);
      upsertPart(turn, part);
    }

    // 取得目前 assistant turn 的 live text part，必要時新建。
    function ensureAssistantTextPart(turn) {
      if (turn.textPart) return turn.textPart;
      var pid = nextPartId(turn, "text");
      var part = {
        partId: pid,
        kind: "text",
        role: "assistant",
        state: "live",
        text: "",
      };
      turn.parts.push(part);
      turn.textPart = part;
      upsertPart(turn, part);
      return part;
    }

    // 把逐字增量寫進目前 live text 節點。
    function appendTextDelta(delta) {
      if (!delta) return;
      var turn = ensureAssistantTurn();
      var part = ensureAssistantTextPart(turn);
      part.text += delta;
      var node = nodeRegistry[part.partId];
      if (node && node.getAttribute("data-state") !== "done") {
        var wasAtBottom = atBottom();
        renderLiveText(node, part.text);
        scrollToBottomIfNeeded(wasAtBottom);
      }
    }

    // 收尾目前 live text 節點：凍結並清除 live 指標。
    function finalizeCurrentText() {
      if (!currentLiveTextNode) return;
      var pid = currentLiveTextNode.getAttribute("data-part-id");
      finalizePart(pid);
    }

    // 凍結一個 part：text 標為 done 並做一次 markdown 渲染；tool 定案狀態。
    function finalizePart(pid) {
      if (!pid) return;
      var node = nodeRegistry[pid];
      if (!node) return;
      var part = node._part;
      if (!part) return;
      if (part.kind === "text") {
        part.state = "done";
        node.setAttribute("data-state", "done");
        if (node === currentLiveTextNode) currentLiveTextNode = null;
        if (
          part.role === "assistant" &&
          currentTurn &&
          currentTurn.textPart === part
        ) {
          currentTurn.textPart = null;
        }
        if (part.role === "assistant") applyMarkdown(node._textEl, part.text || "");
      } else if (part.kind === "tool") {
        part.state = part.tool && part.tool.status === "error" ? "error" : "done";
      }
    }

    // 建一個 live tool part（pending）。
    function makeToolPart(turn, toolBlock) {
      var pid = nextPartId(turn, "tool");
      var part = {
        partId: pid,
        kind: "tool",
        state: "pending",
        tool: {
          id: (toolBlock && toolBlock.id) || "",
          name: (toolBlock && toolBlock.name) || "tool",
          input: toolBlock && toolBlock.input,
          status: "pending",
          result: null,
        },
      };
      turn.parts.push(part);
      return part;
    }

    // 分派一行內層 NDJSON 事件：更新 parts 後 upsert。
    function handleEventLine(rawLine) {
      var ev = parseJson(rawLine);
      if (!ev || typeof ev !== "object") return;
      var type = ev.type;

      if (type === "system") {
        if (ev.subtype === "init") {
          var model = ev.model || (ev.message && ev.message.model) || "";
          if (model) {
            modelLabel.textContent = "model: " + model;
          }
          setStatus("ready", "idle");
        }
        return;
      }

      if (type === "user") {
        var toolResults = extractToolResultBlocks(ev);
        if (toolResults.length > 0) {
          for (var tr = 0; tr < toolResults.length; tr += 1) {
            correlateToolResult(toolResults[tr]);
          }
          setStatus("thinking", "thinking");
          return;
        }
        finalizeCurrentText();
        var userText = extractUserText(ev);
        userText = stripMemoryFence(userText);
        if (userText && userText.trim()) {
          var echoMatched = false;
          if (pendingEcho && Date.now() < pendingEcho.expiresAt) {
            var head = stripAttachmentSuffix(userText).trim();
            if (
              pendingEcho.text &&
              (userText.trim() === pendingEcho.text || head === pendingEcho.text)
            ) {
              echoMatched = true;
            } else if (
              pendingEcho.hasAttachments &&
              userText.indexOf(ATTACHMENT_PROMPT_MARKER) !== -1 &&
              (head === SERVER_DEFAULT_ATTACHMENT_TEXT ||
                (pendingEcho.text && head === pendingEcho.text))
            ) {
              echoMatched = true;
            }
          }
          if (echoMatched) {
            pendingEcho = null;
            setStatus("thinking", "thinking");
            return;
          }
          pendingEcho = null;
          renderedTurnCount += 1;
          var uTurn = newTurn("user");
          var uPid = nextPartId(uTurn, "text");
          var uPart = {
            partId: uPid,
            kind: "text",
            role: "user",
            state: "done",
            text: userText.trim(),
          };
          uTurn.parts.push(uPart);
          upsertPart(uTurn, uPart);
        }
        setStatus("thinking", "thinking");
        return;
      }

      if (type === "stream_event") {
        var event = ev.event || {};
        var delta = event.delta || {};
        var deltaText = "";
        if (delta.type === "text_delta" && typeof delta.text === "string") {
          deltaText = delta.text;
        } else if (typeof delta.text_delta === "string") {
          deltaText = delta.text_delta;
        } else if (delta.text_delta && typeof delta.text_delta.text === "string") {
          deltaText = delta.text_delta.text;
        }
        if (deltaText) {
          appendTextDelta(deltaText);
          setStatus("thinking", "thinking");
        }
        return;
      }

      if (type === "assistant") {
        var content = (ev.message && ev.message.content) || ev.content;
        var fullText = "";
        var tools = [];
        if (typeof content === "string") {
          fullText = content;
        } else if (Array.isArray(content)) {
          for (var i = 0; i < content.length; i += 1) {
            var block = content[i];
            if (!block || typeof block !== "object") continue;
            if (block.type === "text" && typeof block.text === "string") {
              fullText += block.text;
            } else if (block.type === "tool_use") {
              tools.push(block);
            }
          }
        }
        var turn = ensureAssistantTurn();
        var liveText = turn.textPart ? turn.textPart.text || "" : "";
        var hasText = !!(
          (liveText && liveText.trim()) ||
          (fullText && fullText.trim())
        );
        if (fullText && !liveText) {
          var tp = ensureAssistantTextPart(turn);
          var tpNode = nodeRegistry[tp.partId];
          if (!(tpNode && tpNode.getAttribute("data-state") === "done")) {
            tp.text = fullText;
            upsertPart(turn, tp);
          }
        }
        for (var k = 0; k < tools.length; k += 1) {
          finalizeCurrentText();
          var toolPart = makeToolPart(turn, tools[k]);
          upsertPart(turn, toolPart);
          setStatus("running " + toolPart.tool.name, "tool");
        }
        if (hasText || tools.length > 0) renderedTurnCount += 1;
        return;
      }

      if (type === "tool_result") {
        correlateToolResult({
          tool_use_id:
            ev.tool_use_id || (ev.message && ev.message.tool_use_id) || "",
          content: (ev.message && ev.message.content) || ev.content || ev.result,
          is_error: !!(ev.is_error || (ev.message && ev.message.is_error)),
        });
        setStatus("thinking", "thinking");
        return;
      }

      if (type === "result") {
        finalizeCurrentText();
        setStatus("done", "done");
        return;
      }

      if (type === "rate_limit_event") {
        addNotice("system", "⏳ 速率限制", truncate(JSON.stringify(ev), 200));
        return;
      }
    }

    // 從 user 事件抽出所有 tool_result 區塊。
    function extractToolResultBlocks(ev) {
      var content = (ev.message && ev.message.content) || ev.content;
      var out = [];
      if (Array.isArray(content)) {
        for (var i = 0; i < content.length; i += 1) {
          var block = content[i];
          if (block && typeof block === "object" && block.type === "tool_result") {
            out.push({
              tool_use_id: block.tool_use_id || block.toolUseId || "",
              content: block.content,
              is_error: !!block.is_error,
            });
          }
        }
      }
      return out;
    }

    // 把 tool_result 關聯回對應的工具卡（依 tool_use_id，找不到則取最舊的 pending 卡）；
    // 都對不上時落成 notice 卡。
    function correlateToolResult(trBlock) {
      var pid = trBlock.tool_use_id ? toolIndex[trBlock.tool_use_id] : null;
      if (!pid) {
        while (pendingToolQueue.length && !nodeRegistry[pendingToolQueue[0]]) {
          pendingToolQueue.shift();
        }
        pid = pendingToolQueue.length ? pendingToolQueue[0] : null;
      }
      if (pid) {
        var qi = pendingToolQueue.indexOf(pid);
        if (qi !== -1) pendingToolQueue.splice(qi, 1);
        var node = nodeRegistry[pid];
        var part = node && node._part;
        if (part && part.tool) {
          part.tool.status = trBlock.is_error ? "error" : "ok";
          part.tool.result = toolResultText({ content: trBlock.content });
          part.state = trBlock.is_error ? "error" : "done";
          var wasAtBottom = atBottom();
          updateNodeForPart(node, part);
          scrollToBottomIfNeeded(wasAtBottom);
          finalizePart(pid);
          return;
        }
      }
      var body = truncate(
        (toolResultText({ content: trBlock.content }) || "").replace(/\s+$/g, ""),
        600,
      );
      addNotice(
        trBlock.is_error ? "error" : "system",
        trBlock.is_error ? "⚠ tool 錯誤" : "✓ tool 結果",
        body,
      );
    }

    // 從 user 事件抽出文字（content 可能是字串或區塊陣列）。
    function extractUserText(ev) {
      var content = (ev.message && ev.message.content) || ev.content;
      if (content == null) return "";
      if (typeof content === "string") return content;
      if (Array.isArray(content)) {
        var chunks = [];
        for (var i = 0; i < content.length; i += 1) {
          var block = content[i];
          if (typeof block === "string") chunks.push(block);
          else if (block && typeof block.text === "string") chunks.push(block.text);
        }
        return chunks.join("");
      }
      return "";
    }

    // 分派外層協定訊息（ready / event / error）。
    function handleEnvelope(data) {
      var msg = parseJson(data);
      if (!msg || typeof msg !== "object") return;
      if (msg.type === "ready") {
        reconnectAttempt = 0;
        setStatus("ready", "idle");
        return;
      }
      if (msg.type === "event") {
        if (typeof msg.line === "string") handleEventLine(msg.line);
        if (replaying) scheduleReplaySettle();
        return;
      }
      if (msg.type === "error") {
        addNotice("error", "錯誤", msg.message || "stream 錯誤");
        return;
      }
    }

    function cancelReconnect() {
      if (reconnectTimer) {
        clearTimeout(reconnectTimer);
        reconnectTimer = null;
      }
    }

    function scheduleReconnect(sessionId) {
      cancelReconnect();
      if (currentSessionId !== sessionId) return;
      var delay = Math.min(RECONNECT_BASE_MS * Math.pow(2, reconnectAttempt), RECONNECT_MAX_MS);
      reconnectAttempt += 1;
      reconnectTimer = setTimeout(function () {
        reconnectTimer = null;
        if (currentSessionId !== sessionId) return;
        connect(sessionId);
      }, delay);
    }

    function closeSocket() {
      cancelReconnect();
      reconnectAttempt = 0;
      if (ws) {
        var old = ws;
        ws = null;
        try {
          old.onclose = null;
          old.onerror = null;
          old.onmessage = null;
          old.close();
        } catch (e) {
        }
      }
    }

    function connect(sessionId, provider, hasPredecessor) {
      currentProvider = provider || "claude";
      if (!sessionId) {
        closeSocket();
        currentSessionId = null;
        return;
      }
      if (currentSessionId !== sessionId) {
        closeSocket();
        clear();
        currentSessionId = sessionId;
      } else {
        closeSocket();
        clear();
      }
      transcriptOnly = provider === "codex" || !!hasPredecessor;
      if (transcriptOnly) {
        finishReplay();
        modelLabel.textContent = provider === "codex" ? "Codex" : "Claude";
        setStatus("ready", "idle");
        return;
      }
      beginReplay();
      var wsProtocol = location.protocol === "https:" ? "wss:" : "ws:";
      var params = new URLSearchParams();
      params.set("sessionId", sessionId);
      if (token) params.set("token", token);
      var socket;
      try {
        socket = new WebSocket(
          wsProtocol + "//" + location.host + "/ws/stream?" + params.toString(),
        );
      } catch (err) {
        addNotice("error", "連線失敗", err && err.message ? err.message : String(err));
        return;
      }
      ws = socket;
      setStatus("connecting…", "idle");

      socket.addEventListener("open", function () {
        if (ws !== socket) return;
        reconnectAttempt = 0;
      });
      socket.addEventListener("message", function (event) {
        if (ws !== socket) return;
        handleEnvelope(event.data);
      });
      socket.addEventListener("close", function () {
        if (ws !== socket) return;
        ws = null;
        setStatus("斷線，重連中…", "idle");
        if (currentSessionId === sessionId) scheduleReconnect(sessionId);
      });
      socket.addEventListener("error", function () {
        if (ws !== socket) return;
      });
    }

    // 重置 parts 模型。
    function clearModel() {
      nodeRegistry = {};
      toolIndex = {};
      turnIndex = {};
      pendingToolQueue = [];
      currentTurn = null;
      currentLiveTextNode = null;
      turnSeqCounter = 0;
      currentReadGroup = null;
    }

    function clear() {
      log.innerHTML = "";
      clearModel();
      modelLabel.textContent = "";
      setStatus("idle", "idle");
      renderedTurnCount = 0;
      transcriptSnapshot = [];
      pendingEcho = null;
      pendingTranscript = null;
      updateJumpBtn();
    }

    // 送出後立即把使用者訊息畫到視圖，並記錄 pendingEcho 供 WS 回放去重；
    // opts.hasAttachments 表示這次送出帶附件。
    function echoUser(text, images, opts) {
      opts = opts || {};
      finalizeCurrentText();
      var drew = false;
      if (text && text.trim()) {
        drew = true;
        var turn = newTurn("user");
        var pid = nextPartId(turn, "text");
        var part = {
          partId: pid,
          kind: "text",
          role: "user",
          state: "done",
          text: text.trim(),
        };
        turn.parts.push(part);
        upsertPart(turn, part);
      }
      if (images && images.length > 0) {
        drew = true;
        var imgTurn = currentTurn && currentTurn.role === "user" ? currentTurn : newTurn("user");
        var iPid = nextPartId(imgTurn, "image");
        var iPart = {
          partId: iPid,
          kind: "image",
          state: "done",
          images: images,
        };
        imgTurn.parts.push(iPart);
        upsertPart(imgTurn, iPart);
      }
      if (drew) {
        renderedTurnCount += 1;
        pendingEcho = {
          text: text && text.trim() ? text.trim() : "",
          hasAttachments: !!opts.hasAttachments || !!(images && images.length > 0),
          expiresAt: Date.now() + ECHO_DEDUP_TTL_MS,
        };
      }
      setStatus("thinking", "thinking");
    }

    // 渲染歷史逐字稿的一個回合（partId 決定性，重跑為冪等）。
    function renderTurnTranscript(persisted, index) {
      if (!persisted || !persisted.role) return;
      var tid = "bf-" + index;
      var turn = { turnId: tid, role: persisted.role, parts: [], seqByKind: {}, textPart: null };
      turnIndex[tid] = turn;
      if (persisted.role === "system") {
        var notice = {partId: nextPartId(turn, "notice"), kind: "notice", state: "done",
          noticeRole: "system", label: "系統", body: persisted.text || ""};
        turn.parts.push(notice);
        upsertPart(turn, notice);
      } else if (persisted.role === "user") {
        var text = stripMemoryFence(persisted.text || "");
        if (!text.trim()) return;
        var pid = nextPartId(turn, "text");
        var part = {
          partId: pid,
          kind: "text",
          role: "user",
          state: "done",
          text: text.trim(),
        };
        turn.parts.push(part);
        upsertPart(turn, part);
      } else if (persisted.role === "assistant") {
        if (persisted.text && persisted.text.trim()) {
          var aPid = nextPartId(turn, "text");
          var aPart = {
            partId: aPid,
            kind: "text",
            role: "assistant",
            provider: persisted.provider || currentProvider,
            state: "done",
            text: persisted.text.trim(),
          };
          turn.parts.push(aPart);
          upsertPart(turn, aPart);
        }
        if (Array.isArray(persisted.tools)) {
          for (var j = 0; j < persisted.tools.length; j++) {
            var tool = persisted.tools[j];
            var toolName = tool && tool.name ? tool.name : String(tool);
            var toolDetail =
              tool && typeof tool.detail === "string"
                ? tool.detail
                : tool && typeof tool.summary === "string"
                  ? tool.summary
                  : "";
            var tPid = nextPartId(turn, "tool");
            var tPart = {
              partId: tPid,
              kind: "tool",
              state: "done",
              tool: {
                id: (tool && tool.id) || "",
                name: toolName,
                input: null,
                status: "ok",
                result: null,
                detail: toolDetail,
              },
            };
            turn.parts.push(tPart);
            upsertPart(turn, tPart);
          }
        }
      }
    }

    // 只補渲 renderedTurnCount 之後的新回合。
    function renderTranscriptNow(data) {
      var turns = Array.isArray(data && data.turns) ? data.turns : [];
      if (transcriptOnly) {
        var snapshot = turns.map(function (turn) { return JSON.stringify(turn); });
        var prefixMatches = transcriptSnapshot.every(function (turn, i) { return turn === snapshot[i]; });
        if (!prefixMatches) clear();
        transcriptSnapshot = snapshot;
      }
      if (turns.length <= renderedTurnCount) return;
      var wasAtBottom = atBottom();
      for (var i = renderedTurnCount; i < turns.length; i++) {
        renderTurnTranscript(turns[i], i);
      }
      renderedTurnCount = turns.length;
      if (wasAtBottom) log.scrollTop = log.scrollHeight;
      updateJumpBtn();
    }

    function renderTranscript(data) {
      if (replaying) {
        pendingTranscript = data;
        return;
      }
      renderTranscriptNow(data);
    }

    function isConnected() {
      if (transcriptOnly && currentSessionId) return true;
      return ws !== null && ws.readyState === WebSocket.OPEN;
    }

    function clearTranscript() {
      clear();
    }

    function close() {
      closeSocket();
      finishReplay();
      currentSessionId = null;
      transcriptOnly = false;
    }

    function dispose() {
      close();
      try {
        mount.innerHTML = "";
      } catch (e) {
      }
    }

    return {
      connect: connect,
      close: close,
      clear: clear,
      dispose: dispose,
      echoUser: echoUser,
      renderTranscript: renderTranscript,
      clearTranscript: clearTranscript,
      isConnected: isConnected,
      get sessionId() {
        return currentSessionId;
      },
    };
  }

  global.CLItalkStreamView = { create: create, stripMemoryFence: stripMemoryFence };
})(window);
