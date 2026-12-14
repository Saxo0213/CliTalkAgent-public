(function (window, document) {
  "use strict";
  if (!window.__CLITALK_DESKTOP__ || !window.__TAURI__?.core?.invoke) return;
  const controls = document.getElementById("windowControls");
  const topbar = document.getElementById("topbar");
  if (!controls || !topbar) return;
  document.documentElement.classList.add("desktop-shell");
  controls.hidden = false;
  const maximize = document.getElementById("windowMaximize");
  async function action(name) {
    try {
      const maximized = await window.__TAURI__.core.invoke("desktop_window_action", {action:name});
      if (name === "toggleMaximize") {
        maximize.setAttribute("aria-label", maximized ? "還原視窗" : "最大化視窗");
        maximize.setAttribute("title", maximized ? "還原視窗" : "最大化視窗");
      }
    } catch (error) {
      window.console.warn("Window control failed", error);
    }
  }
  document.getElementById("windowMinimize").addEventListener("click", () => action("minimize"));
  maximize.addEventListener("click", () => action("toggleMaximize"));
  document.getElementById("windowClose").addEventListener("click", () => action("hide"));
  const interactive = target => target.closest("button, a, input, select, textarea, [role='button'], [contenteditable='true']");
  topbar.addEventListener("mousedown", event => {
    if (event.button !== 0 || interactive(event.target)) return;
    event.preventDefault();
    return action(event.detail === 2 ? "toggleMaximize" : "drag");
  });
})(window, document);
