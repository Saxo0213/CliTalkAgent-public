(function (global) {
  "use strict";

  function clamp(value, min, max) {
    return Math.max(min, Math.min(max, value));
  }

  function storedNumber(key, fallback) {
    try {
      const raw = Number(localStorage.getItem(key));
      return Number.isFinite(raw) && raw > 0 ? raw : fallback;
    } catch {
      return fallback;
    }
  }

  function base64ToBytes(b64) {
    const binary = atob(b64 || "");
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i += 1) {
      bytes[i] = binary.charCodeAt(i);
    }
    return bytes;
  }

  function cssEscape(value) {
    if (window.CSS?.escape) return window.CSS.escape(value);
    return String(value).replace(/["\\]/g, "\\$&");
  }

  function loadStringArray(key) {
    try {
      const raw = localStorage.getItem(key);
      const values = raw ? JSON.parse(raw) : [];
      return Array.isArray(values) ? values.filter((value) => typeof value === "string") : [];
    } catch {
      return [];
    }
  }

  function loadStoredString(key) {
    try {
      const value = localStorage.getItem(key);
      return value || null;
    } catch {
      return null;
    }
  }

  function loadSet(key) {
    try {
      const raw = localStorage.getItem(key);
      const values = raw ? JSON.parse(raw) : [];
      return new Set(Array.isArray(values) ? values : []);
    } catch {
      return new Set();
    }
  }

  function saveSet(key, set) {
    try {
      localStorage.setItem(key, JSON.stringify(Array.from(set)));
    } catch {
    }
  }

  function formatBytes(bytes) {
    const value = Number(bytes) || 0;
    if (value < 1024) return `${value} B`;
    if (value < 1024 * 1024) return `${(value / 1024).toFixed(1)} KB`;
    return `${(value / 1024 / 1024).toFixed(1)} MB`;
  }

  global.CLItalkUtils = {
    clamp,
    storedNumber,
    base64ToBytes,
    cssEscape,
    loadStringArray,
    loadStoredString,
    loadSet,
    saveSet,
    formatBytes,
  };
})(typeof window !== "undefined" ? window : this);
