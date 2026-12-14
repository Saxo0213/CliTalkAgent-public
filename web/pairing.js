(function () {
  "use strict";
  var POLL_MS = 3000;
  var els = {
    form: document.getElementById("form-step"),
    codeStep: document.getElementById("code-step"),
    name: document.getElementById("name"),
    requestBtn: document.getElementById("request-btn"),
    code: document.getElementById("code"),
    statusLine: document.getElementById("status-line"),
    error: document.getElementById("error"),
  };
  var polling = false;

  function showError(msg) {
    els.error.textContent = msg;
    els.error.hidden = false;
  }
  function clearError() {
    els.error.hidden = true;
  }

  function showCodeStep(code) {
    els.form.hidden = true;
    els.codeStep.hidden = false;
    els.code.textContent = code;
    startPolling();
  }

  function redirectToApp() {
    els.statusLine.textContent = "核可完成，正在進入…";
    els.statusLine.classList.add("ok");
    window.location.href = "/";
  }

  function requestCode() {
    clearError();
    var name = (els.name.value || "").trim();
    if (!name) {
      showError("請先輸入你的稱呼。");
      return;
    }
    els.requestBtn.disabled = true;
    fetch("/api/web-pairing/request", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      credentials: "same-origin",
      body: JSON.stringify({ displayName: name }),
    })
      .then(function (r) { return r.json().then(function (j) { return { ok: r.ok, body: j }; }); })
      .then(function (res) {
        if (!res.ok || !res.body || !res.body.code) {
          els.requestBtn.disabled = false;
          showError((res.body && res.body.error) || "無法取得配對碼，請稍後再試。");
          return;
        }
        showCodeStep(res.body.code);
      })
      .catch(function () {
        els.requestBtn.disabled = false;
        showError("連線失敗，請確認網路後重試。");
      });
  }

  function pollStatus() {
    fetch("/api/web-pairing/status", { credentials: "same-origin" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (j && j.approved) {
          redirectToApp();
          return;
        }
        window.setTimeout(pollStatus, POLL_MS);
      })
      .catch(function () {
        window.setTimeout(pollStatus, POLL_MS);
      });
  }

  function startPolling() {
    if (polling) return;
    polling = true;
    window.setTimeout(pollStatus, POLL_MS);
  }

  // 進頁先探一次配對狀態；已有 token 則直接接續。
  function boot() {
    fetch("/api/web-pairing/status", { credentials: "same-origin" })
      .then(function (r) { return r.json(); })
      .then(function (j) {
        if (j && j.approved) {
          redirectToApp();
        } else if (j && j.pending && j.code) {
          showCodeStep(j.code);
        }
      })
      .catch(function () {});
  }

  els.requestBtn.addEventListener("click", requestCode);
  els.name.addEventListener("keydown", function (e) {
    if (e.key === "Enter") requestCode();
  });
  boot();
})();
