(function (global) {
  "use strict";

  /** HTML 逸出。 */
  function esc(s) {
    return String(s == null ? "" : s)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  /** 行內語法（在已逸出的字串上套用）。 */
  function inline(text) {
    var out = text;
    var codes = [];
    out = out.replace(/`([^`]+)`/g, function (_m, c) {
      codes.push(c);
      return " CODE" + (codes.length - 1) + " ";
    });
    out = out.replace(/\[([^\]]+)\]\(([^)\s]+)\)/g, function (_m, t, u) {
      var safe = /^(https?:\/\/|\/|#)/.test(u) ? u : "#";
      return '<a href="' + safe + '" target="_blank" rel="noopener noreferrer">' + t + "</a>";
    });
    var anchors = [];
    out = out.replace(/<a [^>]*>[\s\S]*?<\/a>/g, function (m) {
      anchors.push(m);
      return " A" + (anchors.length - 1) + " ";
    });
    out = out.replace(
      /(https?:\/\/[^\s<]+[^\s<.,;:!?)\]}'"，。、；：！？）】」』])/g,
      function (u) {
        return '<a href="' + u + '" target="_blank" rel="noopener noreferrer">' + u + "</a>";
      },
    );
    out = out.replace(/ A(\d+) /g, function (_m, i) {
      return anchors[+i];
    });
    out = out.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
    out = out.replace(/(^|[^*])\*([^*\n]+)\*(?!\*)/g, "$1<em>$2</em>");
    out = out.replace(/ CODE(\d+) /g, function (_m, i) {
      return '<code class="inline">' + codes[+i] + "</code>";
    });
    return out;
  }

  /**
   * 將 markdown 文字轉為安全的 HTML 字串。
   * @param {string} src
   * @returns {string}
   */
  function render(src) {
    var text = String(src == null ? "" : src);
    var lines = text.split(/\r?\n/);
    var html = [];
    var i = 0;
    var listType = null;

    function closeList() {
      if (listType) {
        html.push("</" + listType + ">");
        listType = null;
      }
    }

    while (i < lines.length) {
      var line = lines[i];

      var fence = line.match(/^```\s*([\w+-]*)\s*$/);
      if (fence) {
        closeList();
        var lang = fence[1] || "";
        var buf = [];
        i++;
        while (i < lines.length && !/^```\s*$/.test(lines[i])) {
          buf.push(lines[i]);
          i++;
        }
        i++;
        var lineCount = buf.length;
        var head =
          '<div class="code-head"><span class="code-lang">' +
          esc(lang || "code") +
          '</span><button class="code-copy" type="button">複製</button></div>';
        html.push(
          '<pre data-lang="' +
            esc(lang) +
            '" data-lines="' +
            lineCount +
            '">' +
            head +
            "<code>" +
            esc(buf.join("\n")) +
            "</code></pre>",
        );
        continue;
      }

      var heading = line.match(/^(#{1,3})\s+(.*)$/);
      if (heading) {
        closeList();
        var lvl = heading[1].length;
        html.push("<h" + lvl + ">" + inline(esc(heading[2])) + "</h" + lvl + ">");
        i++;
        continue;
      }

      if (/^>\s?/.test(line)) {
        closeList();
        var quote = [];
        while (i < lines.length && /^>\s?/.test(lines[i])) {
          quote.push(lines[i].replace(/^>\s?/, ""));
          i++;
        }
        html.push("<blockquote>" + inline(esc(quote.join(" "))) + "</blockquote>");
        continue;
      }

      if (/^\s*[-*+]\s+/.test(line)) {
        if (listType !== "ul") {
          closeList();
          html.push("<ul>");
          listType = "ul";
        }
        html.push("<li>" + inline(esc(line.replace(/^\s*[-*+]\s+/, ""))) + "</li>");
        i++;
        continue;
      }

      if (/^\s*\d+[.)]\s+/.test(line)) {
        if (listType !== "ol") {
          closeList();
          html.push("<ol>");
          listType = "ol";
        }
        html.push(
          "<li>" + inline(esc(line.replace(/^\s*\d+[.)]\s+/, ""))) + "</li>",
        );
        i++;
        continue;
      }

      if (line.trim() === "") {
        closeList();
        i++;
        continue;
      }

      closeList();
      var para = [];
      while (
        i < lines.length &&
        lines[i].trim() !== "" &&
        !/^```/.test(lines[i]) &&
        !/^(#{1,3})\s+/.test(lines[i]) &&
        !/^>\s?/.test(lines[i]) &&
        !/^\s*[-*+]\s+/.test(lines[i]) &&
        !/^\s*\d+[.)]\s+/.test(lines[i])
      ) {
        para.push(lines[i]);
        i++;
      }
      html.push("<p>" + inline(esc(para.join("\n"))).replace(/\n/g, "<br>") + "</p>");
    }
    closeList();
    return html.join("");
  }

  global.CLItalkMarkdown = { render: render, escape: esc };
})(window);
