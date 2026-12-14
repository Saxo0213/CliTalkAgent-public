(function (global) {
  "use strict";

  var modules = null;
  var loadPromise = null;
  var loadFailed = false;

  var LIGHT_THEME = {
    background: "#ffffff",
    foreground: "#1c2230",
    cursor: "#3b7df0",
    selectionBackground: "#cfe0ff",
  };
  var DARK_THEME = {
    background: "#15181e",
    foreground: "#edf2f7",
    cursor: "#6da2ff",
    selectionBackground: "#34507a",
  };

  var VENDOR_MAP = {
    "@xterm/xterm@5": "/vendor/xterm/xterm.js",
    "@xterm/addon-fit@0.10": "/vendor/xterm/addon-fit.js",
  };

  function importModule(spec) {
    return import(/* @vite-ignore */ VENDOR_MAP[spec] || spec);
  }

  /** 注入 xterm.js 的 CSS（只注入一次）。 */
  function injectCss() {
    if (document.getElementById("xterm-css")) return;
    var link = document.createElement("link");
    link.id = "xterm-css";
    link.rel = "stylesheet";
    link.href = "/vendor/xterm/xterm.css";
    document.head.appendChild(link);
  }

  /** 載入 xterm.js 與 fit addon；冪等。 */
  function load() {
    if (modules) return Promise.resolve(true);
    if (loadFailed) return Promise.resolve(false);
    if (loadPromise) return loadPromise;
    injectCss();
    loadPromise = Promise.all([
      importModule("@xterm/xterm@5"),
      importModule("@xterm/addon-fit@0.10"),
    ])
      .then(function (mods) {
        modules = { xterm: mods[0], fit: mods[1] };
        return true;
      })
      .catch(function (err) {
        loadFailed = true;
        modules = null;
        try {
          global.console &&
            global.console.warn &&
            global.console.warn(
              "[terminal] xterm.js 載入失敗，退回簡易終端機：",
              err,
            );
        } catch (e) {
        }
        return false;
      });
    return loadPromise;
  }

  /** 本地行編輯器：把 xterm onData 的按鍵轉成整行送出（回顯、Backspace、Ctrl+C）。 */
  function attachLineEditor(term, getOnInput) {
    var lineBuffer = "";
    term.onData(function (data) {
      for (var index = 0; index < data.length; index += 1) {
        var ch = data[index];
        var code = ch.charCodeAt(0);
        if (ch === "\r" || ch === "\n") {
          term.write("\r\n");
          var line = lineBuffer;
          lineBuffer = "";
          var cb = getOnInput();
          if (cb) cb(line + "\n");
        } else if (code === 127 || code === 8) {
          if (lineBuffer.length > 0) {
            lineBuffer = lineBuffer.slice(0, -1);
            term.write("\b \b");
          }
        } else if (code === 3) {
          term.write("^C\r\n");
          lineBuffer = "";
        } else if (code < 32) {
        } else {
          lineBuffer += ch;
          term.write(ch);
        }
      }
    });
  }

  /**
   * 滾輪攔截：在 capture 階段攔下 wheel，改捲 xterm 自己的 scrollback，
   * 不轉成滑鼠序列送進 onData。alternate screen 無 scrollback，只吞掉事件。
   */
  function attachWheelScroll(term, mount) {
    function isAltScreen() {
      try {
        return term.buffer && term.buffer.active && term.buffer.active.type === "alternate";
      } catch (e) {
        return false;
      }
    }
    var handler = function (event) {
      try {
        event.preventDefault();
      } catch (e) {
      }
      try {
        event.stopPropagation();
      } catch (e) {
      }
      if (isAltScreen()) return;
      var deltaY = event.deltaY || 0;
      if (!deltaY) return;
      var lines;
      if (event.deltaMode === 1) {
        lines = deltaY;
      } else if (event.deltaMode === 2) {
        lines = deltaY * (term.rows || 24);
      } else {
        var cellPx = 0;
        try {
          var el = term.element;
          var screen = el && el.querySelector(".xterm-screen");
          var rows = term.rows || 0;
          if (screen && rows) cellPx = screen.clientHeight / rows;
        } catch (e) {
        }
        lines = cellPx > 0 ? deltaY / cellPx : (deltaY > 0 ? 3 : -3);
      }
      var step = lines > 0 ? Math.max(1, Math.round(lines)) : Math.min(-1, Math.round(lines));
      try {
        term.scrollLines(step);
      } catch (e) {
      }
    };
    try {
      mount.addEventListener("wheel", handler, { capture: true, passive: false });
    } catch (e) {
      try {
        mount.addEventListener("wheel", handler, true);
      } catch (e2) {
      }
    }
  }

  /** 建立簡易 DOM 終端機（xterm.js 載入失敗時使用）。 */
  function createFallback(mount) {
    mount.innerHTML = "";
    var log = document.createElement("pre");
    log.className = "terminal-fallback-log";
    var form = document.createElement("form");
    form.className = "terminal-fallback-form";
    var input = document.createElement("input");
    input.className = "terminal-fallback-input";
    input.placeholder = "輸入指令後按 Enter";
    input.autocomplete = "off";
    form.appendChild(input);
    mount.appendChild(log);
    mount.appendChild(form);
    var onInputCb = null;
    form.addEventListener("submit", function (event) {
      event.preventDefault();
      var line = input.value;
      input.value = "";
      log.textContent += "$ " + line + "\n";
      log.scrollTop = log.scrollHeight;
      if (onInputCb) onInputCb(line + "\n");
    });
    return {
      write: function (text) {
        log.textContent += text || "";
        log.scrollTop = log.scrollHeight;
      },
      focus: function () {
        input.focus();
      },
      fit: function () {
      },
      setFontSize: function (size) {
        var px = typeof size === "number" && size > 0 ? size : 13;
        try {
          log.style.fontSize = px + "px";
          input.style.fontSize = px + "px";
        } catch (e) {
        }
      },
      dispose: function () {
        mount.innerHTML = "";
      },
      onInput: function (cb) {
        onInputCb = cb;
      },
      rows: 24,
      cols: 80,
      isFallback: true,
    };
  }

  /** 建立終端機；xterm 未載入成功時回退到簡易終端機。 */
  function create(mount, opts) {
    opts = opts || {};
    if (!modules) return createFallback(mount);
    var Terminal = modules.xterm.Terminal;
    var FitAddon = modules.fit.FitAddon;
    var raw = !!opts.raw;
    var displayOnly = !!opts.displayOnly;
    var term = new Terminal({
      cursorBlink: displayOnly ? false : true,
      cursorStyle: displayOnly ? "underline" : "block",
      cursorInactiveStyle: displayOnly ? "none" : "outline",
      disableStdin: displayOnly,
      convertEol: !raw,
      fontFamily: opts.fontFamily || '"Cascadia Code", "Consolas", monospace',
      fontSize: typeof opts.fontSize === "number" && opts.fontSize > 0 ? opts.fontSize : 13,
      scrollback: 10000,
      theme: opts.theme === "dark" ? DARK_THEME : LIGHT_THEME,
    });
    var fitAddon = new FitAddon();
    term.loadAddon(fitAddon);
    term.open(mount);
    try {
      fitAddon.fit();
    } catch (e) {
    }
    // fit 後量實際渲染高度與容器可用高度，溢出就減列，使可視列數等於送給後端的列數。
    function fitTerm() {
      try {
        fitAddon.fit();
      } catch (e) {
        return;
      }
      try {
        clampRowsToContainer();
      } catch (e) {
      }
    }

    function clampRowsToContainer() {
      var el = term.element;
      if (!el || !el.parentElement) return;
      var screen = el.querySelector(".xterm-screen");
      var rows = term.rows || 0;
      if (!rows || !screen) return;
      var cellPx = screen.clientHeight / rows;
      if (!(cellPx > 0)) return;
      var mount = el.parentElement;
      var cs = global.getComputedStyle ? global.getComputedStyle(mount) : null;
      var padY = cs ? (parseFloat(cs.paddingTop) || 0) + (parseFloat(cs.paddingBottom) || 0) : 0;
      var avail = mount.clientHeight - padY;
      if (!(avail > 0)) return;
      var maxRows = Math.max(1, Math.floor((avail + 0.5) / cellPx));
      if (maxRows < rows) {
        try {
          term.resize(term.cols || 80, maxRows);
        } catch (e) {
        }
      }
    }

    var onInputCb = null;
    if (displayOnly) {
    } else if (raw) {
      term.onData(function (data) {
        if (onInputCb) onInputCb(data);
      });
      attachWheelScroll(term, mount);
    } else {
      attachLineEditor(term, function () {
        return onInputCb;
      });
    }
    return {
      write: function (text) {
        term.write(text || "");
      },
      focus: function () {
        try {
          term.focus();
        } catch (e) {
        }
      },
      fit: function () {
        fitTerm();
      },
      setFontSize: function (size) {
        var px = typeof size === "number" && size > 0 ? size : 13;
        try {
          term.options.fontSize = px;
        } catch (e) {
        }
        fitTerm();
      },
      dispose: function () {
        try {
          term.dispose();
        } catch (e) {
        }
      },
      onInput: function (cb) {
        onInputCb = cb;
      },
      get rows() {
        return term.rows || 24;
      },
      get cols() {
        return term.cols || 80;
      },
      isFallback: false,
    };
  }

  global.CLItalkTerminal = { load: load, create: create };
})(window);
